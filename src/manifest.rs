//! `kara.toml` project manifest parsing (CR-24 slice 2).
//!
//! The manifest is the canonical project-identity signal for multi-file
//! compilation — see `docs/design.md § Package System`. For v1 the compiler
//! parses only `[package].name` (required) and `[package].edition` (optional),
//! per `brainstorming/brainstorming_v41.md § P1`. Every other field is
//! **ignored, not rejected**: a user's `[dependencies]`, `[workspace]`, or
//! `[build]` table is accepted but has no effect until the package-manager
//! work lands in a later phase. (Carve-outs that have since landed:
//! `[dependencies]`/`[dev-dependencies]` and the `[target.*]` overlays are
//! structurally parsed, `[build].target` selects the default build triple,
//! and `[build].targets` declares the v1 target matrix for `karac check`
//! multi-target verification — see `parse_build_targets`.) Unknown keys *inside* `[package]` emit a soft
//! warning (so anything outside `{name, edition, version, authors}` surfaces
//! a hint that it is ignored); invalid TOML is a hard error. `version` and
//! `authors` are tolerated silently in v1 — they carry no semantic behavior
//! until the package-manager CR lands, but `karac init` writes them into the
//! canonical template and the scaffolded manifest must not warn on first
//! build (see `docs/design.md § Package System § Required and optional fields`).
//!
//! Project-root discovery walks upward from a starting directory looking for
//! `kara.toml`; the first match wins. If no manifest is found before the
//! filesystem root, callers should emit `E0227 NotInsideKaraProject`. The
//! single-file `karac run file.kara` path does **not** pass through this
//! module — it remains the escape hatch for toy programs and book examples.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::ast::EffectVerbKind;
use crate::effectchecker::{verb_name, Effect};

/// Default language edition for a manifest that omits `[package].edition`.
pub const DEFAULT_EDITION: &str = "2026";

/// Canonical manifest filename.
pub const MANIFEST_FILENAME: &str = "kara.toml";

/// The only edition the v1 compiler knows about. Anything else is rejected so
/// a future edition bump produces a clear error instead of silently compiling
/// against the wrong language rules.
const KNOWN_EDITIONS: &[&str] = &["2026"];

/// The top-level tables (and keys) `kara.toml` reads; anything else is
/// warned about.
const KNOWN_TOP_LEVEL_KEYS: &[&str] = &[
    "package",
    "dependencies",
    "dev-dependencies",
    "build",
    "profile",
    "release",
    "target",
    "lib",
    "link",
    "lints",
    "test",
    "toolchain",
    "wasm",
    "workspace",
];

/// `[package]` keys recognized in v1. Beyond `name` and `edition` (which drive
/// compilation), `version` and `authors` are accepted silently so that
/// manifests emitted by `karac init` (which writes the canonical template) do
/// not warn on first build. Anything outside this set produces a soft warning.
const KNOWN_PACKAGE_KEYS: &[&str] = &[
    "name",
    "edition",
    "version",
    "authors",
    "profile",
    "kara-version",
    "import",
    "public_effects",
];

/// `; did you mean 'x'?` when an unknown manifest key is close to a
/// known one, empty otherwise — a typo'd key is silently ignored, so
/// naming the likely intent is the whole value of the warning.
fn did_you_mean_suffix(key: &str, known: &[&str]) -> String {
    match crate::edit_distance::suggest_similar(key, known) {
        Some(near) => format!("; did you mean '{near}'?"),
        None => String::new(),
    }
}

/// Target execution environment — constrains which effects are legal at
/// `extern` declaration sites and which stdlib layers are available.
///
/// | Profile   | Stdlib layers     | Forbidden at `extern` sites            |
/// |-----------|-------------------|----------------------------------------|
/// | `default` | core + alloc + std| none                                   |
/// | `embedded`| core + alloc      | `allocates(Heap)`                      |
/// | `kernel`  | core only         | `allocates(Heap)`, `panics`, `blocks`, `suspends` |
///
/// Specified as `[package].profile = "embedded"` in `kara.toml`.
/// Absent means `default`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CompileProfile {
    #[default]
    Default,
    Embedded,
    Kernel,
}

impl CompileProfile {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "default" => Some(Self::Default),
            "embedded" => Some(Self::Embedded),
            "kernel" => Some(Self::Kernel),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Embedded => "embedded",
            Self::Kernel => "kernel",
        }
    }

    /// Does this profile forbid `verb(resource)` at `extern` declaration
    /// and effect-checked call sites? The queryable form of the
    /// forbidden-effect table in this type's doc comment — the single
    /// source of truth consumed by `effectchecker::extern_ffi`
    /// (build-profile gating) and `effectchecker::profile_compat`
    /// (`#[profile(...)]`-attribute gating), which previously each carried
    /// their own copy of this match. `default` forbids nothing; `embedded`
    /// forbids `allocates(Heap)` specifically; `kernel` forbids `allocates`
    /// of *any* resource plus `panics` / `blocks` / `suspends`.
    pub fn forbids(self, verb: &EffectVerbKind, resource: &str) -> bool {
        match self {
            Self::Default => false,
            Self::Embedded => matches!(verb, EffectVerbKind::Allocates) && resource == "Heap",
            Self::Kernel => matches!(
                verb,
                EffectVerbKind::Allocates
                    | EffectVerbKind::Panics
                    | EffectVerbKind::Blocks
                    | EffectVerbKind::Suspends
            ),
        }
    }

    /// `forbids` over a whole `Effect`. Convenience for call sites that
    /// already hold an `Effect` rather than its parts.
    pub fn forbids_effect(self, effect: &Effect) -> bool {
        self.forbids(&effect.verb, &effect.resource)
    }

    /// The profile's forbidden-effect set, made queryable per the
    /// prerequisite entry (phase-8 `[profile]`-table substrate). The
    /// canonical representative list mirroring this type's doc-comment
    /// table; the `kernel` `allocates` entry is shown in its `Heap`
    /// representative form, but the precise membership test (`kernel`
    /// forbids `allocates` of *any* resource) lives in [`Self::forbids`].
    /// Used for introspection and to drive the moot-knob scaffold below.
    pub fn forbidden_effects(self) -> Vec<Effect> {
        let heap = |verb| Effect {
            verb,
            resource: "Heap".to_string(),
        };
        let bare = |verb| Effect {
            verb,
            resource: String::new(),
        };
        match self {
            Self::Default => Vec::new(),
            Self::Embedded => vec![heap(EffectVerbKind::Allocates)],
            Self::Kernel => vec![
                heap(EffectVerbKind::Allocates),
                bare(EffectVerbKind::Panics),
                bare(EffectVerbKind::Blocks),
                bare(EffectVerbKind::Suspends),
            ],
        }
    }
}

/// Panic strategy — how a panic propagates once raised (design.md § Panic
/// Strategy, phase-8-stdlib-floor `panic = "unwind" | "abort"` entry).
///
/// - `Unwind` — walk the stack running cleanup (RC decs, `Drop`s) to each
///   frame, the substrate `catch_panic[T]` / `extern "C-unwind"` needs.
/// - `Abort` — run the panic handler, then terminate immediately (no unwind
///   tables, no cleanup walk). v1's model — smaller binaries, no `.eh_frame`.
///
/// Selected per profile via `[profile] panic = "unwind" | "abort"`; when the
/// key is absent the profile-dependent default applies
/// ([`ProfileConfig::panic_strategy`]). NOTE: only the manifest parse +
/// defaults + threading land at v1 — the `Unwind` *codegen* (invoke /
/// personality / landingpad split) is v1.x-gated, so recording `Unwind` here
/// is inert until that slice lands; v1 codegen is abort-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PanicStrategy {
    Unwind,
    Abort,
}

impl PanicStrategy {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "unwind" => Some(Self::Unwind),
            "abort" => Some(Self::Abort),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unwind => "unwind",
            Self::Abort => "abort",
        }
    }
}

/// One typed `[profile]`-table knob that governs a runtime effect, paired
/// with the effect it guards. Registered by a downstream knob entry (e.g.
/// `panic_on_alloc_failure`, which guards `allocates(Heap)`) when the knob
/// is set, so the moot-flag scaffold can reject it on a profile whose
/// forbidden set already covers the guarded effect. The substrate defines
/// the carrier; downstream entries populate it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileKnob {
    /// The `[profile]`-table key as written, e.g. `"panic_on_alloc_failure"`.
    pub name: String,
    /// Verb of the effect this knob governs.
    pub guarded_verb: EffectVerbKind,
    /// Resource of the guarded effect (`"Heap"`, or `""` for the
    /// resourceless execution verbs).
    pub guarded_resource: String,
}

/// Typed per-`[profile]`-table knob carrier — the shared substrate every
/// per-profile boolean/string knob threads through (`panic_on_alloc_failure`,
/// `panic = "unwind"|"abort"`, future `bounds_checks`/`overflow_checks`).
/// Subsumes the scalar [`CompileProfile`] selector so the active profile and
/// its knobs travel as one object from manifest parse → `Pipeline` → effect
/// checker. At the substrate layer it carries no typed knob fields yet;
/// downstream entries each add their typed field plus, when the knob guards a
/// runtime effect, a [`ProfileKnob`] registration in `guarded_knobs`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileConfig {
    /// Active compile profile — the `[package].profile` selector (or a
    /// `[target.*.profile]` override applied by the build pipeline).
    pub profile: CompileProfile,
    /// Knobs that govern a runtime effect, collected at parse time. The
    /// moot-flag pass rejects any whose guarded effect is already forbidden
    /// outright by `profile`. Empty at the substrate layer.
    pub guarded_knobs: Vec<ProfileKnob>,
    /// `[profile] panic_on_alloc_failure` (phase-8-stdlib-floor item 3).
    /// `None` = unset (the `true` default — panicking allocators allowed);
    /// `Some(false)` = hard mode (the typechecker rejects every panicking-alloc
    /// site, item 4, and requires the `try_*` companions, item 2). When the key
    /// is present a [`ProfileKnob`] guarding `allocates(Heap)` is registered in
    /// `guarded_knobs`, so the moot-flag pass rejects it on `embedded`/`kernel`
    /// (heap already forbidden → the flag is meaningless).
    pub panic_on_alloc_failure: Option<bool>,
    /// `[profile] panic = "unwind" | "abort"` (phase-8-stdlib-floor
    /// `panic = "unwind" | "abort"` entry, slice 1). `None` = unset → the
    /// profile-dependent default applies ([`Self::panic_strategy`]);
    /// `Some(strategy)` = explicitly selected. Orthogonal to
    /// `panic_on_alloc_failure` (that gates *whether* a panic is raised on OOM;
    /// this gates *how* any panic propagates), so it registers no
    /// `ProfileKnob` — it is meaningful under every profile.
    pub panic: Option<PanicStrategy>,
    /// `[package].public_effects = "declared" | "inferred"` (design.md
    /// § Effect inference): whether a `pub fn` must declare its effects. A
    /// package setting, not a `[profile]` knob; it rides here because this
    /// is the object every pipeline takes from the manifest.
    pub public_effects: crate::effectchecker::PublicEffectsPolicy,
    /// In a program of several packages, where each other package's code
    /// is and the policy its own manifest sets: a package's public
    /// functions are held to its own setting, never to the root's.
    pub package_effects: Vec<PackageEffects>,
    /// The root package's first import of each dependency that sets
    /// `public_effects = "inferred"`, where the
    /// `inferred_dependency_effects` lint reports it.
    pub inferred_imports: Vec<InferredImport>,
    /// A package's combined source: each declaration a rename gave another
    /// name, as `(name in the combined text, module-path name)` (`make__a`
    /// is `a.make`), and each module file's byte range with its dotted
    /// path, so a report names a function by its source path
    /// (B-2026-11-25-52).
    pub shown_names: Vec<(String, String)>,
    pub module_ranges: Vec<(usize, usize, String)>,
    /// Each copied file of a package's combined source, as
    /// [`crate::library_imports::FileCopy`]: an import a use in that file
    /// needs goes into that file, after its own imports (B-2026-11-27-16).
    pub import_points: Vec<crate::library_imports::FileCopy>,
}

/// One package's code in a program of several: the span offsets
/// `start..end` are its modules', `package` the name they are imported
/// under (empty for the standard library), `policy` its `public_effects`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageEffects {
    pub start: usize,
    pub end: usize,
    pub package: String,
    pub policy: crate::effectchecker::PublicEffectsPolicy,
    /// The module's path, dotted (`lib.util`), where the range is one
    /// module's; empty otherwise.
    pub module: String,
}

/// An import of a dependency whose public effects are inferred: the
/// package's import name and the import's place in the program's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InferredImport {
    pub package: String,
    pub line: usize,
    pub column: usize,
    pub offset: usize,
    pub length: usize,
}

impl ProfileConfig {
    /// The `public_effects` policy of the package whose code is at `offset`.
    pub fn public_effects_at(&self, offset: usize) -> crate::effectchecker::PublicEffectsPolicy {
        self.package_effects
            .iter()
            .find(|p| (p.start..p.end).contains(&offset))
            .map_or(self.public_effects, |p| p.policy)
    }

    /// Carrier for `profile` with no knobs — the form used everywhere a
    /// bare [`CompileProfile`] was threaded before the substrate landed.
    pub fn with_profile(profile: CompileProfile) -> Self {
        Self {
            profile,
            guarded_knobs: Vec::new(),
            panic_on_alloc_failure: None,
            panic: None,
            public_effects: Default::default(),
            package_effects: Vec::new(),
            inferred_imports: Vec::new(),
            shown_names: Vec::new(),
            module_ranges: Vec::new(),
            import_points: Vec::new(),
        }
    }

    /// Effective `panic_on_alloc_failure` value — `true` (the default) unless
    /// the manifest explicitly set it to `false`. The "hard mode" predicate the
    /// typechecker's panicking-alloc rejection pass (item 4) gates on.
    pub fn panics_on_alloc_failure(&self) -> bool {
        self.panic_on_alloc_failure.unwrap_or(true)
    }

    /// Effective panic strategy — the explicit `[profile] panic` value, or the
    /// default when unset.
    ///
    /// **v1 defaults every profile to `Abort`.** v1's panic model is abort-only
    /// (the checklist's re-tiering note: the `unwind` codegen — invoke /
    /// personality / landingpad — is v1.x-gated, and defaulting `app`/`lib` to
    /// `unwind` would reverse the binary-size win the launch leads with by
    /// pulling `.eh_frame` / DWARF unwind tables back in). The spec's
    /// per-profile `app`/`lib` → `unwind` default is therefore the *v1.x*
    /// end-state: when slice 9 lands the unwind codegen, the `default` arm here
    /// flips to `Unwind`. Until then an *explicit* `panic = "unwind"` is the
    /// only way to select `Unwind`, and the build entry rejects it loudly
    /// (`reject_unsupported_panic_strategy`) — the correct interim posture.
    pub fn panic_strategy(&self) -> PanicStrategy {
        self.panic.unwrap_or(match self.profile {
            // v1: abort for every profile (see doc above). The `default` arm
            // becomes `PanicStrategy::Unwind` when the slice-9 unwind codegen
            // ships.
            CompileProfile::Default | CompileProfile::Embedded | CompileProfile::Kernel => {
                PanicStrategy::Abort
            }
        })
    }

    /// Moot-flag rejection scaffold. A knob that toggles a runtime effect is
    /// *moot* when the active profile already forbids that effect outright —
    /// e.g. `panic_on_alloc_failure` on `embedded`/`kernel`, which forbid the
    /// heap entirely, so there is no allocation to fail over. Returns one
    /// human-readable message per moot knob; the manifest parser surfaces
    /// each as a hard [`ManifestError::ProfileKnobMoot`]. The rejection logic
    /// is centralised here so a downstream knob only has to register its
    /// [`ProfileKnob`] — it never re-derives the heap-forbidding test.
    pub fn moot_knob_errors(&self) -> Vec<String> {
        self.guarded_knobs
            .iter()
            .filter(|k| self.profile.forbids(&k.guarded_verb, &k.guarded_resource))
            .map(|k| {
                format!(
                    "`[profile].{}` is moot under the `{}` profile: it governs `{}`, which that profile already forbids outright",
                    k.name,
                    self.profile.as_str(),
                    render_effect(&k.guarded_verb, &k.guarded_resource),
                )
            })
            .collect()
    }
}

impl From<CompileProfile> for ProfileConfig {
    fn from(profile: CompileProfile) -> Self {
        Self::with_profile(profile)
    }
}

/// Render `verb(resource)` for diagnostics, dropping the parens for the
/// resourceless execution verbs. Shares `effectchecker::verb_name` so the
/// spelling matches the effect checker's own diagnostics.
fn render_effect(verb: &EffectVerbKind, resource: &str) -> String {
    if resource.is_empty() {
        verb_name(verb)
    } else {
        format!("{}({})", verb_name(verb), resource)
    }
}

/// Parsed manifest surface. Everything beyond `name`, `edition`, and the
/// optional `[test.resources]` table is dropped on the floor in v1;
/// `warnings` carries soft notices about unknown keys encountered inside
/// `[package]` so the CLI can surface them.
#[derive(Debug, Clone)]
pub struct Manifest {
    pub name: String,
    /// `[package].version`, a semver version; `None` when the key is
    /// absent. A dependent's `version` requirement on a path dependency is
    /// read against it (B-2026-11-21-78).
    pub version: Option<semver::Version>,
    pub edition: String,
    /// Target execution environment. Controls which effects are legal at
    /// `extern` declaration sites and which stdlib layers are available.
    /// Defaults to `CompileProfile::Default` when absent from the manifest.
    pub profile: CompileProfile,
    /// Optional `[test.resources]` table — maps a fully-qualified resource
    /// path (e.g. `"db.UserDB"`) to the shell command that probes whether
    /// the resource is healthy. Used by `karac test` to gate
    /// `#[test(requires: [...])]` tests; missing or empty tables fall
    /// back to the env-var probe (`KARA_RESOURCE_*`). Stored as a
    /// `BTreeMap` so iteration order is stable across runs (only matters
    /// when surfaced in diagnostics, but cheap to guarantee).
    pub test_resources: BTreeMap<String, String>,
    /// `[test].timeout_seconds` — package-wide per-test timeout default
    /// for `karac test`, in seconds (numeric, no unit suffix). `None`
    /// when absent, in which case the runner falls back to the
    /// `KARAC_TEST_TIMEOUT_SECS` env var and then the built-in 30 s
    /// default. Precedence (phase-7 line 847 sub-steps 2+3): a per-test
    /// `#[test(timeout_seconds: N)]` attribute > this manifest value >
    /// the env var > 30 s.
    pub test_timeout_seconds: Option<u64>,
    /// `[package].kara-version` — the minimum compiler version this
    /// package requires (MSRV in Rust parlance). Lifted at parse time
    /// from the raw string into a `semver::VersionReq` (Cargo-style
    /// constraint vocabulary, same as `DependencySpec` versions) so the
    /// resolver can intersect it against the active toolchain version
    /// in a uniform way. `None` when the field is absent.
    pub kara_version: Option<semver::VersionReq>,
    /// `[package].import` — the import name dependents write as a path's
    /// first segment instead of the package name (design.md § Packages and
    /// manifests). Validated as an identifier. `None` when absent, and the
    /// import name is then `name` with each `-` mapped to `_`
    /// ([`Manifest::import_name`]).
    pub import: Option<String>,
    /// `alias = "..."` on a `[dependencies]` entry, keyed by the entry's
    /// name: the import name THIS package uses for that dependency,
    /// overriding the dependency's own `[package].import` and its name.
    pub dependency_aliases: BTreeMap<String, String>,
    /// `alias` on a `[dev-dependencies]` entry, as for `dependency_aliases`.
    pub dev_dependency_aliases: BTreeMap<String, String>,
    /// `[dependencies]` table — structured capture of every entry. v1
    /// parses but does not resolve; the resolver (PubGrub) attaches as
    /// a future slice and consumes this map. `BTreeMap` keeps iteration
    /// stable for deterministic diagnostic output. Empty when the table
    /// is absent or empty.
    pub dependencies: BTreeMap<String, DependencySpec>,
    /// `[dev-dependencies]` — same shape as `dependencies`. Resolver
    /// will include these only when building test artifacts (see the
    /// `[dev-dependencies]` excluded-from-non-test-builds entry in the
    /// 5.5 tracker). Empty when the table is absent.
    pub dev_dependencies: BTreeMap<String, DependencySpec>,
    /// `[workspace.dependencies]` — declared on the workspace-root
    /// manifest. Members reference these via `name = { workspace = true }`
    /// entries; the graph-materialization slice (`src/dep_graph.rs`)
    /// dereferences a member's `Workspace` spec by looking up the
    /// matching key here. Empty when the manifest carries no
    /// `[workspace]` table or no nested `dependencies` sub-table.
    pub workspace_dependencies: BTreeMap<String, DependencySpec>,
    /// `true` when this manifest declares a `[workspace]` table — i.e. it is a
    /// workspace *root*, independent of whether that table carries a nested
    /// `dependencies` sub-table (a workspace may declare only `members`).
    /// Distinguishes "workspace root with no shared deps" (empty
    /// `workspace_dependencies` but a real `[workspace]`) from "ordinary
    /// package" (no `[workspace]` at all) — the signal `dep_graph`'s
    /// workspace-root-upward discovery keys on when building a *member*
    /// package whose own manifest is not the root (resolver follow-up (g)).
    pub is_workspace_root: bool,
    /// `[workspace].members`: the member packages' directories, relative to
    /// this manifest's. Empty without a `[workspace]` table.
    pub workspace_members: Vec<String>,
    /// A virtual workspace root: a `[workspace]` table and no `[package]`
    /// (B-2026-11-13-50). It names no package of its own; `karac build`,
    /// `check` and `test` at it run in each member.
    pub is_virtual: bool,
    /// `[target.<triple>.dependencies]` — per-target dependency
    /// overlays keyed by target triple. The build pipeline picks the
    /// matching entry (if any) for the active target and merges it
    /// onto `dependencies` before dep graph materialization. Empty
    /// when no `[target.*.dependencies]` block is declared. See
    /// `merge_target_overlay`.
    pub target_dependencies: BTreeMap<String, BTreeMap<String, DependencySpec>>,
    /// `[target.<triple>.dev-dependencies]` — per-target dev-dep
    /// overlays, same merge contract as `target_dependencies` but
    /// activated only under test-mode resolution (line 884).
    pub target_dev_dependencies: BTreeMap<String, BTreeMap<String, DependencySpec>>,
    /// `[target.<triple>.profile]` — per-target compile-profile
    /// override. When the active target matches one of these keys,
    /// the entry replaces `profile` for the build pipeline (extern-
    /// site effect rules + stdlib layer gating follow the override).
    /// Empty when no `[target.*.profile]` is declared.
    pub target_profile_overrides: BTreeMap<String, CompileProfile>,
    /// `[build].target` — default target triple for `karac build`
    /// when `--target` isn't passed. `None` falls back to the host
    /// triple (`build_cache::host_target_triple`). Captured at parse
    /// time so the build pipeline reads it without re-walking the
    /// TOML table.
    pub build_default_target: Option<String>,
    /// `[build].targets` — the v1 compilation targets this package
    /// declares (closed set: `target::V1_TARGETS`). Drives `karac
    /// check` multi-target verification: with two or more declared
    /// targets, check runs the full pipeline once per target,
    /// parameterizing the target-provided resource set each time
    /// (design.md § Cross-target Compilation > `karac check` Under
    /// Multiple Targets). Empty when undeclared — check then runs
    /// single-pass under the default (`native`) target. Distinct from
    /// `[build].target` (a rustc-style triple selecting the manifest
    /// overlay for `karac build`).
    pub build_targets: Vec<String>,
    /// `[build].registry-proxy` — a per-project registry proxy URL, so a
    /// package can pin its mirror in the manifest instead of relying on
    /// each contributor exporting `KARAC_REGISTRY_PROXY`. Validated at
    /// parse time to be a non-empty `http(s)://` string. It is the middle
    /// tier of the proxy-URL precedence chain resolved by
    /// [`crate::registry_proxy::ProxyConfig::resolve`]: the
    /// `KARAC_REGISTRY_PROXY` env var (when non-empty) beats this, and this
    /// beats the built-in default. `None` when the key is absent.
    pub build_registry_proxy: Option<String>,
    /// `[build].registry` — a per-project *direct* upstream registry URL,
    /// the source a `--no-proxy` build fetches from directly (bypassing the
    /// proxy; registry-proxy follow-ups (j)/(k), direct-from-source).
    /// Validated at parse time to be a non-empty `http(s)://` string. It is
    /// the lower tier of the direct-registry precedence chain resolved by
    /// [`crate::registry_proxy::resolve_direct_registry_url`]: the
    /// `KARAC_REGISTRY_URL` env var (when non-empty) beats this, and there is
    /// no default (no live public upstream). `None` when the key is absent.
    pub build_registry: Option<String>,
    /// `[lints]` table — project-wide lint posture, the global mirror of
    /// source-level `#[allow(...)]` / `#[deny(...)]`. Empty struct when
    /// the table is absent. The CLI lifts this into the typechecker's
    /// `CliLintOverrides` so resolution flows through the same cascade
    /// as the per-source `#[allow]` family (source attribute beats CLI
    /// flag beats `[lints]` beats registry default). Today exposes one
    /// knob, `allow_unstable_api`, with more lifted as the surface
    /// grows (e.g., a future `allow = ["lint_name"]` array).
    ///
    /// Phase-8 line 49 / design.md § v1 Positioning > Stable surface
    /// vs. unstable extension points.
    pub lints: ManifestLints,
    /// `[release] target-cpu = "<name>"` — project-declared CPU baseline
    /// override for codegen (phase-10 `--target-cpu`; design.md § CPU
    /// Baseline Targeting). Lowest tier of the precedence chain:
    /// `--target-cpu` CLI flag, then `KARAC_TARGET_CPU` env var, then
    /// this value, then the per-target default table in
    /// `codegen/driver.rs`. The name
    /// is validated against LLVM's per-target CPU registry at build
    /// time, not here — the manifest layer has no LLVM access (codegen
    /// containment) and the valid set depends on the active target.
    /// `None` when the table or key is absent.
    pub release_target_cpu: Option<String>,
    /// `[release] target-features = "<+feat,-feat,…>"` — project-declared
    /// feature-string override for codegen (phase-10 `--target-features`;
    /// design.md § CPU Baseline Targeting > Feature-string override).
    /// Lowest tier of its own precedence chain (`--target-features` CLI
    /// flag, then `KARAC_TARGET_FEATURES` env var, then this value),
    /// resolved independently of `release_target_cpu`'s chain. Token
    /// shape (`+`/`-` prefixes, names in LLVM's per-target feature
    /// registry) is validated at build time, not here — same containment
    /// rationale as `release_target_cpu` above. `None` when absent.
    pub release_target_features: Option<String>,
    /// `[release] cpu-baseline = "v1" | "v2" | "v3" | "v4"` — the
    /// arch-portable CPU baseline knob (design.md § Multiversioning >
    /// `cpu-baseline`). A single target-agnostic level whose feature
    /// implications are per-architecture ([`cpu_baseline_native_override`]
    /// maps `v3` → `x86-64-v3` on x86-64 / `+v8.4a` on aarch64, etc.). It
    /// is the LOWEST tier of the CPU chain — below `release_target_cpu` on
    /// x86-64 (which names a concrete CPU) and below `release_target_features`
    /// on aarch64 (where the level lowers to an architecture-version feature).
    /// The value is validated to be one of `v1`..`v4` HERE (a closed set that
    /// needs no LLVM access, unlike a raw CPU name); the mapped result rides
    /// the existing build-time CPU/feature validation. `None` when absent —
    /// which keeps the current per-target default (no silent baseline flip;
    /// the design's `v3` default is a separate, deploy-set-narrowing decision
    /// tracked in the checklist).
    pub release_cpu_baseline: Option<String>,
    /// `[profile.dev] runtime_debug_metadata` and the same key in
    /// `[profile.release]` (design.md § Debugger contract): whether a build
    /// of that profile carries the runtime debug metadata. `None` when
    /// absent: a dev build does, a release build does not (B-2026-11-05-36).
    pub dev_runtime_debug_metadata: Option<bool>,
    pub release_runtime_debug_metadata: Option<bool>,
    /// `[toolchain] wasm-tools = "<version>"` — exact-version pin for the
    /// external `wasm-tools` binary that `--bindings component` shells out
    /// to for embedded-WIT componentization (design.md § Component Model
    /// emission — the spec stays out of the compiler; the pin keeps builds
    /// reproducible). Checked verbatim against `wasm-tools --version` at
    /// build time by `componentize::resolve_wasm_tools`; a mismatch is a
    /// hard error there, not here (the manifest layer never probes PATH).
    /// `None` when the table or key is absent — any discovered version is
    /// then accepted.
    pub toolchain_wasm_tools: Option<String>,
    /// `[wasm] pool-size = <n>` — worker-pool size baked into the JS glue
    /// for `--features wasm-threads` builds (phase-10 wasm-threads entry;
    /// design.md § WASM Concurrency Lowering). Overrides the load-time
    /// `navigator.hardwareConcurrency` default. The manifest *tunes* the
    /// threaded build; it can never *enable* one — the COOP/COEP
    /// deployment contract belongs at the CLI flag where it's visible.
    /// `None` when absent.
    pub wasm_pool_size: Option<u32>,
    /// `[wasm] fallback = false` — opt out of the SAB-unavailable
    /// graceful degradation: instead of `console.warn` + loading the
    /// sequential module, the glue hard-errors at load time. Both
    /// modules are still emitted (the artifact set never depends on
    /// deploy-environment knobs). `None`/absent means fallback enabled.
    pub wasm_fallback: Option<bool>,
    /// `[wasm] max-memory-pages = <n>` — `--max-memory` (in 64 KiB wasm
    /// pages) for the threaded module's shared memory. Shared memories
    /// must declare a maximum; default mirrors rustc's own
    /// wasm32-wasip1-threads target default (16384 pages = 1 GiB).
    /// `None` when absent.
    pub wasm_max_memory_pages: Option<u32>,
    /// `[profile]` table — the typed per-profile knob carrier. Subsumes the
    /// scalar `profile` selector above and carries every per-profile knob
    /// (`panic_on_alloc_failure`, `panic = "unwind"|"abort"`, … as those
    /// entries land) in one object threaded to the effect checker. At the
    /// substrate layer the table recognises no knob keys yet, so this is
    /// always `ProfileConfig::with_profile(self.profile)` with an empty knob
    /// set; unknown `[profile]` keys soft-warn like the rest of the manifest.
    pub profile_config: ProfileConfig,
    /// `[link] libs = [...]` — external native libraries the linker must
    /// pull in for this package, appended to the `cc` line as `-l<name>`
    /// after the runtime archive. The motivating consumer is the
    /// self-hosted codegen leg, which links `libLLVM-18` to call the
    /// LLVM-C API (`docs/spikes/self-hosting-llvm-c-ffi.md` § Linking);
    /// the directive is general-purpose foreign-library linking. Names are
    /// bare linker stems (`"LLVM-18"`, not `"libLLVM-18.dylib"`). Empty
    /// when the `[link]` table or its `libs` key is absent. The manifest
    /// says *which* libraries; `[link].search-paths` says *where* — the
    /// split mirrors how `llvm-sys` separates source FFI from build-time
    /// `llvm-config` discovery.
    pub link_libs: Vec<String>,
    /// `[link] search-paths = [...]` — directories the linker searches for
    /// the `link_libs`, appended to the `cc` line as `-L<path>`. Typically
    /// populated from `llvm-config --libdir` of the same LLVM prefix the
    /// Rust stage pins (`LLVM_SYS_231_PREFIX`), which is environment-
    /// specific and therefore a build/manifest concern, not a source-level
    /// `extern` attribute. Empty when absent.
    pub link_search_paths: Vec<String>,
    /// `[lib] name = "..."` — the produced library artifact's stem (no
    /// `lib` prefix / extension), for a `--crate-type staticlib/cdylib`
    /// project build (additive-interop Slice 2, project-mode `[lib]`).
    /// `None` → the package `name` is used. Symmetric to `[link]`, which
    /// links *foreign* libraries *into* the build; `[lib]` describes the
    /// library *this* project *produces*.
    pub lib_name: Option<String>,
    /// `[lib] crate-type = "staticlib" | "cdylib"` — the default artifact
    /// kind when `karac build` runs with no `--crate-type` flag. `None` →
    /// an executable (the historical default). A CLI `--crate-type`
    /// overrides this.
    pub lib_crate_type: Option<String>,
    pub warnings: Vec<ManifestWarning>,
}

/// `[lints]` table contents lifted from the manifest. Defaults are
/// "no global override" — equivalent to no `[lints]` block at all.
/// Each field maps to a CLI-side lint override in
/// `crate::lints::CliLintOverrides`.
#[derive(Debug, Clone, Default)]
pub struct ManifestLints {
    /// `[lints].allow_unstable_api = true` — globally suppresses the
    /// `unstable_api` lint, opting the entire build into the
    /// `#[unstable]`-gated stdlib surface. Phase-8 line 49 prereq 4.
    /// Source-level `#[deny(unstable_api)]` still wins per the
    /// cascade's "inner scope is most specific authority" rule
    /// ([`crate::lints::effective_level_for_module_lint`]).
    pub allow_unstable_api: bool,
}

/// One `[dependencies]` (or `[dev-dependencies]`) entry. Three shapes are
/// recognized today; `[target.X.dependencies]` and `[workspace.dependencies]`
/// have their own future slices (see line 836 / line 1129 in
/// `docs/implementation_checklist/phase-5-diagnostics.md`).
///
/// - `Registry { version }`: the bare-string shorthand `name = "1.2"` or
///   `name = { version = "1.2" }`. Version strings parse as Cargo-style
///   comparators via `semver::VersionReq` — bare `"1.2"` means `^1.2.0`
///   (i.e. `>=1.2.0, <2.0.0`); `"=1.2.3"` exact; `">=1.0, <1.5"` range.
/// - `Path { path, version }`: `name = { path = "../foo" }`, optionally with
///   a `version` for publication compatibility.
/// - `Git { url, reference, version }`: `name = { git = "https://…" }` with
///   at most one of `branch` / `tag` / `rev`, optionally with `version`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DependencySpec {
    Registry {
        version: semver::VersionReq,
    },
    Path {
        path: PathBuf,
        version: Option<semver::VersionReq>,
    },
    Git {
        url: String,
        reference: Option<GitRef>,
        version: Option<semver::VersionReq>,
    },
    /// `name = { workspace = true }` — the entry's source is the
    /// workspace root's `[workspace.dependencies]` table. v1's slice 1
    /// captures the intent; the workspace-resolver slice will dereference
    /// it against the workspace root before the resolver runs.
    Workspace,
}

/// Git-dep ref selector — at most one is honored per entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitRef {
    Branch(String),
    Tag(String),
    Rev(String),
}

/// Recognized keys inside an inline-table dependency entry. Anything outside
/// this set produces a soft warning so typos surface without rejecting the
/// build. `workspace` is reserved for the future workspace-dependencies slice;
/// today it produces the same soft warning as any other unknown key (with a
/// hint pointing at the future-slice entry).
const KNOWN_DEPENDENCY_KEYS: &[&str] = &[
    "version",
    "path",
    "git",
    "branch",
    "tag",
    "rev",
    "workspace",
    "alias",
];

/// A soft, non-fatal manifest observation — e.g. an unknown `[package]` key.
/// Carries a line number when available so `karac` can point at it.
#[derive(Debug, Clone)]
pub struct ManifestWarning {
    pub line: Option<usize>,
    pub message: String,
}

/// Fatal manifest load / parse errors. `NotInsideKaraProject` maps to
/// `E0227`; the rest are generic manifest diagnostics surfaced by the CLI.
#[derive(Debug)]
pub enum ManifestError {
    NotInsideKaraProject {
        searched_from: PathBuf,
    },
    FileRead {
        path: PathBuf,
        error: String,
    },
    InvalidToml {
        path: PathBuf,
        message: String,
    },
    MissingPackageSection {
        path: PathBuf,
    },
    MissingPackageName {
        path: PathBuf,
    },
    InvalidFieldType {
        path: PathBuf,
        key: String,
        expected: &'static str,
    },
    InvalidPackageName {
        path: PathBuf,
        value: String,
    },
    UnknownEdition {
        path: PathBuf,
        value: String,
    },
    InvalidTestResource {
        path: PathBuf,
        key: String,
        expected: &'static str,
    },
    /// `[dependencies]` or `[dev-dependencies]` table value is the wrong
    /// shape (e.g. an integer in place of a string-or-inline-table).
    InvalidDependencySpec {
        path: PathBuf,
        table: &'static str,
        name: String,
        message: String,
    },
    /// `[build].targets` entry problem — unknown v1 target name or a
    /// duplicate entry. Hard error rather than soft warning: a typo'd
    /// target would otherwise silently drop a target from the `karac
    /// check` verification matrix.
    InvalidBuildTargets {
        path: PathBuf,
        message: String,
    },
    /// A `[profile]`-table knob is moot under the active profile because the
    /// profile already forbids the effect the knob governs (e.g.
    /// `panic_on_alloc_failure` on a heap-forbidding `embedded`/`kernel`
    /// profile). Produced by the moot-flag scaffold
    /// ([`ProfileConfig::moot_knob_errors`]); `message` is the rendered
    /// explanation.
    ProfileKnobMoot {
        path: PathBuf,
        message: String,
    },
}

impl ManifestError {
    /// Diagnostic code for this error, when one is assigned. Only
    /// `NotInsideKaraProject` has a formal code in CR-24 slice 2 — other
    /// parse-side errors share a generic bucket until the structured
    /// diagnostic registry gains a manifest phase.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            ManifestError::NotInsideKaraProject { .. } => Some("E0227"),
            _ => None,
        }
    }
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManifestError::NotInsideKaraProject { searched_from } => write!(
                f,
                "not inside a Kāra project: no `{}` found in `{}` or any parent directory. Add a `{}` or run a single file with `karac run file.kara`.",
                MANIFEST_FILENAME,
                searched_from.display(),
                MANIFEST_FILENAME,
            ),
            ManifestError::FileRead { path, error } => {
                write!(f, "cannot read `{}`: {}", path.display(), error)
            }
            ManifestError::InvalidToml { path, message } => {
                write!(f, "invalid TOML in `{}`: {}", path.display(), message)
            }
            ManifestError::MissingPackageSection { path } => write!(
                f,
                "`{}` is missing the required `[package]` section",
                path.display(),
            ),
            ManifestError::MissingPackageName { path } => write!(
                f,
                "`{}` is missing the required `[package].name` key",
                path.display(),
            ),
            ManifestError::InvalidFieldType {
                path,
                key,
                expected,
            } => write!(
                f,
                "`{}`: `[package].{}` must be {}",
                path.display(),
                key,
                expected,
            ),
            ManifestError::InvalidPackageName { path, value } if value.is_empty() => write!(
                f,
                "`{}`: `[package].name` cannot be empty (got `\"\"`)",
                path.display(),
            ),
            ManifestError::InvalidPackageName { path, value } => write!(
                f,
                "`{}`: `[package].name = \"{}\"` is not a package name: a dependent imports \
                 from it by name, `-` read as `_`, so that must be an identifier; \
                 did you mean `name = \"{}\"`?",
                path.display(),
                value,
                suggest_package_name(value),
            ),
            ManifestError::UnknownEdition { path, value } => write!(
                f,
                // design.md §4's wording (B-2026-11-06-23).
                "`{}`: unknown edition \"{}\"; this compiler supports editions up to \"{}\"",
                path.display(),
                value,
                KNOWN_EDITIONS.last().copied().unwrap_or("2026"),
            ),
            ManifestError::InvalidTestResource {
                path,
                key,
                expected,
            } => write!(
                f,
                "`{}`: `[test.resources].\"{}\"` must be {}",
                path.display(),
                key,
                expected,
            ),
            ManifestError::InvalidDependencySpec {
                path,
                table,
                name,
                message,
            } => write!(
                f,
                "`{}`: `[{}].{}`: {}",
                path.display(),
                table,
                name,
                message,
            ),
            ManifestError::InvalidBuildTargets { path, message } => {
                write!(f, "`{}`: `[build].targets`: {}", path.display(), message)
            }
            ManifestError::ProfileKnobMoot { path, message } => {
                write!(f, "`{}`: {}", path.display(), message)
            }
        }
    }
}

/// Walk up from `start_dir` looking for `kara.toml`. Returns the directory
/// containing the manifest (the *project root*), not the manifest path itself.
/// The search stops at the filesystem root; callers that want to surface
/// `E0227` should map `None` to `ManifestError::NotInsideKaraProject`.
pub fn discover_project_root(start_dir: &Path) -> Option<PathBuf> {
    let mut cursor = if start_dir.is_absolute() {
        start_dir.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(start_dir)
    };
    loop {
        if cursor.join(MANIFEST_FILENAME).is_file() {
            return Some(cursor);
        }
        if !cursor.pop() {
            return None;
        }
    }
}

/// Convenience: walk up from `start_dir`, locate the project root, and parse
/// its manifest. Returns `(project_root, manifest)` on success.
pub fn load_from_cwd(start_dir: &Path) -> Result<(PathBuf, Manifest), ManifestError> {
    match discover_project_root(start_dir) {
        Some(root) => {
            let manifest = load_from_root(&root)?;
            Ok((root, manifest))
        }
        None => Err(ManifestError::NotInsideKaraProject {
            searched_from: start_dir.to_path_buf(),
        }),
    }
}

/// Load and parse the `kara.toml` at `project_root/kara.toml`.
pub fn load_from_root(project_root: &Path) -> Result<Manifest, ManifestError> {
    let path = project_root.join(MANIFEST_FILENAME);
    let source = fs::read_to_string(&path).map_err(|e| ManifestError::FileRead {
        path: path.clone(),
        error: e.to_string(),
    })?;
    parse_manifest(&path, &source)
}

/// Parse a manifest source string. The caller supplies `path` only for use
/// in error messages — nothing here touches the filesystem.
pub fn parse_manifest(path: &Path, source: &str) -> Result<Manifest, ManifestError> {
    let table: toml::Table =
        source
            .parse()
            .map_err(|e: toml::de::Error| ManifestError::InvalidToml {
                path: path.to_path_buf(),
                message: e.message().to_string(),
            })?;

    // A `[workspace]` with no `[package]` is a virtual workspace root
    // (B-2026-11-13-50): it reads as a package named `workspace` with
    // nothing else of its own.
    let is_virtual = table.get("package").is_none()
        && table.get("workspace").and_then(|w| w.as_table()).is_some();
    let virtual_package = is_virtual.then(|| {
        let mut t = toml::Table::new();
        t.insert("name".into(), toml::Value::String("workspace".into()));
        toml::Value::Table(t)
    });
    let package = table
        .get("package")
        .or(virtual_package.as_ref())
        .ok_or_else(|| ManifestError::MissingPackageSection {
            path: path.to_path_buf(),
        })?
        .as_table()
        .ok_or_else(|| ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: "package".to_string(),
            expected: "a table (e.g. `[package]`)",
        })?;

    let name = match package.get("name") {
        Some(toml::Value::String(s)) => {
            // A dependent writes the name, `-` read as `_`, as an import
            // path's first segment, so that form must be an identifier
            // (review-thread ruling 2026-11-21, B-2026-11-22-34).
            if s.is_empty() || !is_import_identifier(&s.replace('-', "_")) {
                return Err(ManifestError::InvalidPackageName {
                    path: path.to_path_buf(),
                    value: s.clone(),
                });
            }
            s.clone()
        }
        Some(_) => {
            return Err(ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: "name".to_string(),
                expected: "a string",
            });
        }
        None => {
            return Err(ManifestError::MissingPackageName {
                path: path.to_path_buf(),
            });
        }
    };

    let profile = match package.get("profile") {
        Some(toml::Value::String(s)) => {
            CompileProfile::parse(s.as_str()).ok_or_else(|| ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: "profile".to_string(),
                expected: "one of \"default\", \"embedded\", or \"kernel\"",
            })?
        }
        Some(_) => {
            return Err(ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: "profile".to_string(),
                expected: "a string (\"default\", \"embedded\", or \"kernel\")",
            });
        }
        None => CompileProfile::Default,
    };

    let public_effects = match package.get("public_effects") {
        Some(toml::Value::String(s)) if s == "declared" => {
            crate::effectchecker::PublicEffectsPolicy::Declared
        }
        Some(toml::Value::String(s)) if s == "inferred" => {
            crate::effectchecker::PublicEffectsPolicy::Inferred
        }
        Some(_) => {
            return Err(ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: "public_effects".to_string(),
                expected: "\"declared\" or \"inferred\"",
            });
        }
        None => crate::effectchecker::PublicEffectsPolicy::Declared,
    };

    let edition = match package.get("edition") {
        Some(toml::Value::String(s)) => {
            if !KNOWN_EDITIONS.contains(&s.as_str()) {
                return Err(ManifestError::UnknownEdition {
                    path: path.to_path_buf(),
                    value: s.clone(),
                });
            }
            s.clone()
        }
        Some(_) => {
            return Err(ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: "edition".to_string(),
                expected: "a string",
            });
        }
        None => DEFAULT_EDITION.to_string(),
    };

    // `[package].version` is a semver version, as design.md § 4 writes it
    // (review-thread ruling 2026-11-16): a dependent's requirement is read
    // against it, so `"one"` or `"1.0"` is refused here, not passed over.
    let version = match package.get("version") {
        Some(toml::Value::String(v)) if semver::Version::parse(v).is_ok() => {
            semver::Version::parse(v).ok()
        }
        Some(toml::Value::String(_)) => {
            return Err(ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: "version".to_string(),
                expected: "a semver version: MAJOR.MINOR.PATCH, such as \"0.1.0\"",
            });
        }
        Some(_) => {
            return Err(ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: "version".to_string(),
                expected: "a string holding a semver version, such as \"0.1.0\"",
            });
        }
        None => None,
    };

    // `authors` is a list of strings, as `karac init` writes it; a bare
    // string or a number is a typo to report, not a value to drop
    // (review-thread ruling 2026-11-21, B-2026-11-22-34).
    match package.get("authors") {
        Some(toml::Value::Array(a)) if a.iter().all(|v| v.is_str()) => {}
        Some(_) => {
            return Err(ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: "authors".to_string(),
                expected: "a list of strings, such as [\"Alice <alice@example.com>\"]",
            });
        }
        None => {}
    }

    // `version` and `authors` are recognized at `[package]` level but carry no
    // v1 semantic behavior — they parse silently so `karac init`'s canonical
    // manifest does not warn on first build. Anything else inside `[package]`
    // produces a soft warning so real typos surface without blocking the build.
    let mut warnings = Vec::new();
    // A top-level table the manifest does not read is a typo as likely as an
    // unknown `[package]` key, so it is reported the same way
    // (review-thread ruling 2026-11-21, B-2026-11-22-34).
    for key in table.keys() {
        if !KNOWN_TOP_LEVEL_KEYS.contains(&key.as_str()) {
            warnings.push(ManifestWarning {
                line: None,
                message: format!(
                    "unknown table `[{key}]`{} — ignored in 0.8 (recognized: {})",
                    did_you_mean_suffix(key, KNOWN_TOP_LEVEL_KEYS),
                    KNOWN_TOP_LEVEL_KEYS.join(", ")
                ),
            });
        }
    }
    for key in package.keys() {
        if !KNOWN_PACKAGE_KEYS.contains(&key.as_str()) {
            warnings.push(ManifestWarning {
                line: None,
                message: format!(
                    "unknown key `[package].{key}`{} — ignored in 0.8 (reserved for a later release)",
                    did_you_mean_suffix(key, KNOWN_PACKAGE_KEYS)
                ),
            });
        }
    }

    // `[package].kara-version` — optional MSRV constraint. Wrong
    // type is a hard error (typos shouldn't silently disable the
    // constraint); absent is the common case. Slice 6 of the
    // PubGrub-resolver entry lifts the raw string into a structured
    // `VersionReq` so the resolver intersects it uniformly against
    // the active toolchain. Parse failure surfaces as an
    // `InvalidFieldType` so the diagnostic shape stays consistent
    // with every other manifest-side validation.
    let kara_version = match package.get("kara-version") {
        Some(toml::Value::String(s)) => {
            if s.trim().is_empty() {
                return Err(ManifestError::InvalidFieldType {
                    path: path.to_path_buf(),
                    key: "kara-version".to_string(),
                    expected: "a non-empty version constraint (e.g. \"1.0\" or \">=1.2, <2.0\")",
                });
            }
            match semver::VersionReq::parse(s) {
                Ok(req) => Some(req),
                Err(_) => {
                    return Err(ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: "kara-version".to_string(),
                        expected: "a valid Cargo-style semver constraint (e.g. \"1.0\", \"^1.2\", \">=1.0, <2.0\")",
                    });
                }
            }
        }
        Some(_) => {
            return Err(ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: "kara-version".to_string(),
                expected: "a string version constraint",
            });
        }
        None => None,
    };

    let import = match package.get("import") {
        Some(toml::Value::String(s)) if is_import_identifier(s) => Some(s.clone()),
        Some(_) => {
            return Err(ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: "import".to_string(),
                expected: "an identifier string (e.g. \"data\")",
            });
        }
        None => None,
    };

    let test_resources = parse_test_resources(path, &table)?;
    let test_timeout_seconds = parse_test_timeout_seconds(path, &table)?;
    let dependencies = parse_dependencies_table(path, &table, "dependencies", &mut warnings)?;
    let dev_dependencies =
        parse_dependencies_table(path, &table, "dev-dependencies", &mut warnings)?;
    let dependency_aliases = parse_dependency_aliases(path, &table, "dependencies")?;
    let dev_dependency_aliases = parse_dependency_aliases(path, &table, "dev-dependencies")?;
    check_import_name_collisions(
        path,
        &dependencies,
        &dependency_aliases,
        &dev_dependencies,
        &dev_dependency_aliases,
    )?;
    let workspace_dependencies = parse_workspace_dependencies(path, &table, &mut warnings)?;
    // A `[workspace]` table (validated as a table by `parse_workspace_dependencies`
    // above if present) marks this manifest as a workspace root — even when it
    // carries no `[workspace.dependencies]`.
    let is_workspace_root = table.get("workspace").and_then(|w| w.as_table()).is_some();
    let workspace_members = parse_workspace_members(path, &table)?;
    let (target_dependencies, target_dev_dependencies, target_profile_overrides) =
        parse_target_tables(path, &table, &mut warnings)?;
    let build_default_target = parse_build_default_target(path, &table)?;
    let build_targets = parse_build_targets(path, &table)?;
    let build_registry_proxy = parse_build_registry_proxy(path, &table)?;
    let build_registry = parse_build_registry(path, &table)?;
    let lints = parse_lints_table(path, &table, &mut warnings)?;
    let (release_target_cpu, release_target_features, release_cpu_baseline) =
        parse_release_table(path, &table, &mut warnings)?;
    let (dev_runtime_debug_metadata, release_runtime_debug_metadata) =
        parse_debug_metadata_keys(path, &table)?;
    let toolchain_wasm_tools = parse_toolchain_table(path, &table, &mut warnings)?;
    let (wasm_pool_size, wasm_fallback, wasm_max_memory_pages) =
        parse_wasm_table(path, &table, &mut warnings)?;
    let mut profile_config = parse_profile_table(path, &table, profile, &mut warnings)?;
    profile_config.public_effects = public_effects;
    let (link_libs, link_search_paths) = parse_link_table(path, &table, &mut warnings)?;
    let (lib_name, lib_crate_type) = parse_lib_table(path, &table, &mut warnings)?;

    // Stable order across package-key + dependency warnings — same sort key
    // (message string) used as before, but now applied after the full
    // accumulation so diagnostic output is deterministic regardless of which
    // table contributed a given warning.
    warnings.sort_by(|a, b| a.message.cmp(&b.message));

    Ok(Manifest {
        name,
        version,
        edition,
        profile,
        test_resources,
        test_timeout_seconds,
        kara_version,
        import,
        dependency_aliases,
        dev_dependency_aliases,
        dependencies,
        dev_dependencies,
        workspace_dependencies,
        is_workspace_root,
        workspace_members,
        is_virtual,
        target_dependencies,
        target_dev_dependencies,
        target_profile_overrides,
        build_default_target,
        build_targets,
        build_registry_proxy,
        build_registry,
        lints,
        release_target_cpu,
        release_target_features,
        release_cpu_baseline,
        dev_runtime_debug_metadata,
        release_runtime_debug_metadata,
        toolchain_wasm_tools,
        wasm_pool_size,
        wasm_fallback,
        wasm_max_memory_pages,
        profile_config,
        link_libs,
        link_search_paths,
        lib_name,
        lib_crate_type,
        warnings,
    })
}

/// Parse the `[profile]` table when present — the typed per-profile knob
/// carrier (design.md § Project Profiles / § Panic Strategy). Distinct from
/// the scalar `[package].profile` selector, whose value is passed in as
/// `profile`: this table holds *knobs*, not the profile name. At the
/// substrate layer NO knob keys are recognised yet — the downstream
/// `panic_on_alloc_failure` and `panic = "unwind"|"abort"` entries each add
/// their typed key here (a recognised-key arm in the loop below) and, when
/// the knob guards a runtime effect, register a [`ProfileKnob`] so the
/// moot-flag pass can reject it. Until then every key soft-warns — the same
/// drop-on-the-floor discipline as `[wasm]` / `[release]`. A non-table
/// `profile` value hard-errors; an absent table yields a knob-empty config.
///
/// After building the config, the moot-flag scaffold
/// ([`ProfileConfig::moot_knob_errors`]) rejects any registered knob the
/// active profile already forbids outright. With no knobs registered the
/// pass is a no-op; it is wired here so a downstream knob lights it up for
/// free.
fn parse_profile_table(
    path: &Path,
    table: &toml::Table,
    profile: CompileProfile,
    warnings: &mut Vec<ManifestWarning>,
) -> Result<ProfileConfig, ManifestError> {
    let mut config = ProfileConfig::with_profile(profile);
    let Some(value) = table.get("profile") else {
        return Ok(config);
    };
    let profile_table = value
        .as_table()
        .ok_or_else(|| ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: "profile".to_string(),
            expected: "a table (e.g. `[profile]`)",
        })?;
    for (key, val) in profile_table {
        match key.as_str() {
            // `panic_on_alloc_failure` (phase-8-stdlib-floor item 3) — `bool`,
            // default `true`. `false` is hard mode: the typechecker rejects
            // every panicking-alloc site (item 4). Present-and-typed → record
            // the value and register a `ProfileKnob` guarding `allocates(Heap)`
            // so the moot-flag pass below rejects it on a heap-forbidding
            // profile (`embedded`/`kernel`), where the flag is meaningless.
            "panic_on_alloc_failure" => match val {
                toml::Value::Boolean(b) => {
                    config.panic_on_alloc_failure = Some(*b);
                    config.guarded_knobs.push(ProfileKnob {
                        name: "panic_on_alloc_failure".to_string(),
                        guarded_verb: EffectVerbKind::Allocates,
                        guarded_resource: "Heap".to_string(),
                    });
                }
                _ => {
                    return Err(ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: "profile.panic_on_alloc_failure".to_string(),
                        expected: "a boolean (e.g. `panic_on_alloc_failure = false`)",
                    });
                }
            },
            // `panic = "unwind" | "abort"` (phase-8-stdlib-floor
            // `panic = "unwind" | "abort"` entry, slice 1). A string naming the
            // strategy; an unknown value names the valid set (mirroring how an
            // unknown `[package].profile` string is rejected — the manifest
            // layer reports invalid enum values via `InvalidFieldType`, it has
            // no symbolic-code diagnostics). No `ProfileKnob`: the strategy is
            // meaningful under every profile, so it is never moot.
            "panic" => match val {
                toml::Value::String(s) => {
                    config.panic = Some(PanicStrategy::parse(s.as_str()).ok_or_else(|| {
                        ManifestError::InvalidFieldType {
                            path: path.to_path_buf(),
                            key: "profile.panic".to_string(),
                            expected: "one of \"unwind\" or \"abort\"",
                        }
                    })?);
                }
                _ => {
                    return Err(ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: "profile.panic".to_string(),
                        expected: "a string (\"unwind\" or \"abort\")",
                    });
                }
            },
            // `[profile.release]` is the release build profile, read by
            // `parse_release_table`.
            "release" => {}
            // `[profile.dev]`: the ordinary build profile (design.md § Build
            // profiles). `runtime_debug_metadata` is read by
            // `parse_debug_metadata_keys`; every other key soft-warns under
            // its own name.
            "dev" => match val.as_table() {
                Some(dev) => {
                    for key in dev.keys().filter(|k| *k != "runtime_debug_metadata") {
                        warnings.push(ManifestWarning {
                            line: None,
                            message: format!(
                                "unknown key `[profile.dev].{key}`{} — ignored in 0.8 (reserved for a later release)",
                                    did_you_mean_suffix(key, &["runtime_debug_metadata"])
                            ),
                        });
                    }
                }
                None => {
                    return Err(ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: "profile.dev".to_string(),
                        expected: "a table (e.g. `[profile.dev]`)",
                    });
                }
            },
            // Unknown keys soft-warn (reserved for later `[profile]` knobs) —
            // same drop-on-the-floor discipline as `[wasm]` / `[release]`.
            other => warnings.push(ManifestWarning {
                line: None,
                message: format!(
                    "unknown key `[profile].{other}`{} — ignored in 0.8 (reserved for a later release)",
                    did_you_mean_suffix(
                        other,
                        &["panic", "panic_on_alloc_failure", "release", "dev"],
                    )
                ),
            }),
        }
    }
    // Moot-flag rejection scaffold (no-op until a knob registers a guarded
    // effect). Surface the first moot knob as a hard error.
    if let Some(message) = config.moot_knob_errors().into_iter().next() {
        return Err(ManifestError::ProfileKnobMoot {
            path: path.to_path_buf(),
            message,
        });
    }
    Ok(config)
}

/// Parse the `[link]` table when present — external native-library linking
/// (design.md § Linker Control Attributes > Foreign-library linking). Two
/// recognised keys, each an array of non-empty strings:
///
/// - `libs` — bare linker stems appended as `-l<name>` (`"LLVM-18"` →
///   `-lLLVM-18`), *not* full filenames.
/// - `search-paths` — directories appended as `-L<path>`, where the libs
///   live (typically `llvm-config --libdir`).
///
/// The motivating consumer is the self-hosted codegen leg linking
/// `libLLVM-18` (`docs/spikes/self-hosting-llvm-c-ffi.md` § Linking); the
/// directive is general foreign-library linking. Unknown keys soft-warn
/// (reserved for later link knobs, e.g. `frameworks`); a wrong-typed value
/// or a non-string / empty-string array element hard-errors so a typo can't
/// silently drop a library from the link line. Absent table → two empty
/// vecs. The libdir is *not* validated here (the manifest layer never
/// probes the filesystem) — a missing path surfaces as a linker error at
/// build time, the same posture as a typo'd `-L` anywhere else.
fn parse_link_table(
    path: &Path,
    table: &toml::Table,
    warnings: &mut Vec<ManifestWarning>,
) -> Result<(Vec<String>, Vec<String>), ManifestError> {
    let Some(value) = table.get("link") else {
        return Ok((Vec::new(), Vec::new()));
    };
    let link_table = value
        .as_table()
        .ok_or_else(|| ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: "link".to_string(),
            expected: "a table (e.g. `[link]`)",
        })?;
    let mut libs = Vec::new();
    let mut search_paths = Vec::new();
    for (key, val) in link_table {
        match key.as_str() {
            "libs" => {
                libs = parse_link_string_array(path, "link.libs", val)?;
            }
            "search-paths" => {
                search_paths = parse_link_string_array(path, "link.search-paths", val)?;
            }
            other => warnings.push(ManifestWarning {
                line: None,
                message: format!(
                    "unknown key `[link].{other}`{} — ignored in 0.8 (reserved for a later release)",
                    did_you_mean_suffix(other, &["libs", "search-paths"])
                ),
            }),
        }
    }
    Ok((libs, search_paths))
}

/// Parse the `[lib]` table when present — the produced-library descriptor
/// for a `--crate-type staticlib/cdylib` project build (additive-interop
/// Slice 2, project-mode `[lib]`; design.md § Exported C ABI). Two keys:
///
/// - `name` — the artifact stem (`"kernels"` → `libkernels.a` / `.so` /
///   `.h`). Absent → the package `name`.
/// - `crate-type` — `"staticlib"` or `"cdylib"`, the default artifact kind
///   when `karac build` runs with no `--crate-type` flag. A CLI flag wins.
///
/// Unknown keys soft-warn (reserved); a wrong-typed value or an unknown
/// `crate-type` string hard-errors so a typo can't silently produce an
/// executable. Absent table → `(None, None)`.
fn parse_lib_table(
    path: &Path,
    table: &toml::Table,
    warnings: &mut Vec<ManifestWarning>,
) -> Result<(Option<String>, Option<String>), ManifestError> {
    let Some(value) = table.get("lib") else {
        return Ok((None, None));
    };
    let lib_table = value
        .as_table()
        .ok_or_else(|| ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: "lib".to_string(),
            expected: "a table (e.g. `[lib]`)",
        })?;
    let mut name = None;
    let mut crate_type = None;
    for (key, val) in lib_table {
        match key.as_str() {
            "name" => {
                let s = val
                    .as_str()
                    .ok_or_else(|| ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: "lib.name".to_string(),
                        expected: "a string",
                    })?;
                if s.trim().is_empty() {
                    return Err(ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: "lib.name".to_string(),
                        expected: "a non-empty string",
                    });
                }
                name = Some(s.to_string());
            }
            "crate-type" => {
                let s = val
                    .as_str()
                    .ok_or_else(|| ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: "lib.crate-type".to_string(),
                        expected: "a string (`staticlib` or `cdylib`)",
                    })?;
                match s {
                    "staticlib" | "cdylib" => crate_type = Some(s.to_string()),
                    _ => {
                        return Err(ManifestError::InvalidFieldType {
                            path: path.to_path_buf(),
                            key: "lib.crate-type".to_string(),
                            expected: "one of `staticlib` or `cdylib`",
                        })
                    }
                }
            }
            other => warnings.push(ManifestWarning {
                line: None,
                message: format!(
                    "unknown key `[lib].{other}`{} — ignored in 0.8 (reserved for a later release)",
                    did_you_mean_suffix(other, &["name", "crate-type"])
                ),
            }),
        }
    }
    Ok((name, crate_type))
}

/// Parse a `[link]`-table value that must be an array of non-empty strings.
/// `key` is the dotted manifest key (`"link.libs"`) used in the error's
/// `expected` clause. A non-array value, a non-string element, or an
/// empty/whitespace-only element all hard-error — each would otherwise emit
/// a malformed or meaningless `-l` / `-L` flag onto the `cc` line.
fn parse_link_string_array(
    path: &Path,
    key: &'static str,
    val: &toml::Value,
) -> Result<Vec<String>, ManifestError> {
    let arr = val
        .as_array()
        .ok_or_else(|| ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: key.to_string(),
            expected: "an array of strings (e.g. `[\"LLVM-18\"]`)",
        })?;
    let mut out = Vec::with_capacity(arr.len());
    for elem in arr {
        match elem {
            toml::Value::String(s) if !s.trim().is_empty() => out.push(s.trim().to_string()),
            _ => {
                return Err(ManifestError::InvalidFieldType {
                    path: path.to_path_buf(),
                    key: key.to_string(),
                    expected: "an array of non-empty strings (e.g. `[\"LLVM-18\"]`)",
                });
            }
        }
    }
    Ok(out)
}

/// Parse the `[release]` table when present. Recognised keys at v1:
/// `target-cpu` (non-empty string — the CPU baseline override) and
/// `target-features` (non-empty string — the feature-string override),
/// both per design.md § CPU Baseline Targeting. Unknown keys soft-warn
/// (reserved for later release-profile knobs); a wrong-typed or empty
/// value for a known key hard-errors so a typo can't silently drop the
/// override. Absent table → `(None, None)`.
/// Parsed `[release]` codegen-config triple: `(target-cpu, target-features,
/// cpu-baseline)` — each `None` when its key is absent.
type ReleaseTableConfig = (Option<String>, Option<String>, Option<String>);

///
/// design.md § Build profiles and § CPU Baseline Targeting spell the table
/// `[profile.release]` (B-2026-11-05-12: it was ignored as an unknown
/// `[profile]` key). The bare `[release]` spelling, which came first, is
/// still read, with a warning naming the new one; a key set in
/// `[profile.release]` wins.
fn parse_release_table(
    path: &Path,
    table: &toml::Table,
    warnings: &mut Vec<ManifestWarning>,
) -> Result<ReleaseTableConfig, ManifestError> {
    let legacy = match table.get("release") {
        Some(value) => {
            let t = value
                .as_table()
                .ok_or_else(|| ManifestError::InvalidFieldType {
                    path: path.to_path_buf(),
                    key: "release".to_string(),
                    expected: "a table (e.g. `[profile.release]`)",
                })?;
            warnings.push(ManifestWarning {
                line: None,
                message: "`[release]` is spelled `[profile.release]`; the old spelling is \
                          still read, and a key in `[profile.release]` wins"
                    .to_string(),
            });
            parse_release_keys(path, t, "release", warnings)?
        }
        None => (None, None, None),
    };
    let current = match table
        .get("profile")
        .and_then(|p| p.as_table())
        .and_then(|p| p.get("release"))
    {
        Some(value) => {
            let t = value
                .as_table()
                .ok_or_else(|| ManifestError::InvalidFieldType {
                    path: path.to_path_buf(),
                    key: "profile.release".to_string(),
                    expected: "a table (e.g. `[profile.release]`)",
                })?;
            parse_release_keys(path, t, "profile.release", warnings)?
        }
        None => (None, None, None),
    };
    Ok((
        current.0.or(legacy.0),
        current.1.or(legacy.1),
        current.2.or(legacy.2),
    ))
}

/// The keys of one release table, `[profile.release]` or the older
/// `[release]`; `prefix` names it in diagnostics.
fn parse_release_keys(
    path: &Path,
    release_table: &toml::Table,
    prefix: &str,
    warnings: &mut Vec<ManifestWarning>,
) -> Result<ReleaseTableConfig, ManifestError> {
    let mut target_cpu = None;
    let mut target_features = None;
    let mut cpu_baseline = None;
    for (key, val) in release_table {
        match key.as_str() {
            "cpu-baseline" => match val {
                toml::Value::String(s) if matches!(s.trim(), "v1" | "v2" | "v3" | "v4") => {
                    cpu_baseline = Some(s.trim().to_string());
                }
                _ => {
                    return Err(ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: format!("{prefix}.cpu-baseline"),
                        expected: "one of the strings \"v1\", \"v2\", \"v3\", \"v4\"",
                    });
                }
            },
            "target-cpu" => match val {
                toml::Value::String(s) if !s.trim().is_empty() => {
                    target_cpu = Some(s.trim().to_string());
                }
                _ => {
                    return Err(ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: format!("{prefix}.target-cpu"),
                        expected: "a non-empty CPU name string (e.g. \"apple-m1\", \"x86-64-v3\")",
                    });
                }
            },
            "target-features" => match val {
                toml::Value::String(s) if !s.trim().is_empty() => {
                    target_features = Some(s.trim().to_string());
                }
                _ => {
                    return Err(ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: format!("{prefix}.target-features"),
                        expected:
                            "a non-empty feature list string (e.g. \"+aes,-outline-atomics\")",
                    });
                }
            },
            // Read by `parse_debug_metadata_keys`, from `[profile.release]`
            // only: the bare `[release]` spelling predates the key.
            "runtime_debug_metadata" if prefix == "profile.release" => {}
            other => warnings.push(ManifestWarning {
                line: None,
                message: format!(
                    "unknown key `[{prefix}].{other}`{} — ignored in 0.8 (reserved for a later release)",
                    did_you_mean_suffix(
                        other,
                        if prefix == "profile.release" {
                            &[
                                "cpu-baseline",
                                "target-cpu",
                                "target-features",
                                "runtime_debug_metadata",
                            ][..]
                        } else {
                            &["cpu-baseline", "target-cpu", "target-features"][..]
                        },
                    )
                ),
            }),
        }
    }
    Ok((target_cpu, target_features, cpu_baseline))
}

/// `runtime_debug_metadata = true|false` in `[profile.dev]` and in
/// `[profile.release]` (design.md § Debugger contract, § Build profiles;
/// B-2026-11-05-36): `None` where the key is absent. A value that is not a
/// boolean is an error.
fn parse_debug_metadata_keys(
    path: &Path,
    table: &toml::Table,
) -> Result<(Option<bool>, Option<bool>), ManifestError> {
    let read = |name: &str| -> Result<Option<bool>, ManifestError> {
        let value = table
            .get("profile")
            .and_then(|p| p.as_table())
            .and_then(|p| p.get(name))
            .and_then(|t| t.as_table())
            .and_then(|t| t.get("runtime_debug_metadata"));
        match value {
            None => Ok(None),
            Some(toml::Value::Boolean(b)) => Ok(Some(*b)),
            Some(_) => Err(ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: format!("profile.{name}.runtime_debug_metadata"),
                expected: "a boolean (true or false)",
            }),
        }
    };
    Ok((read("dev")?, read("release")?))
}

/// Map the arch-portable `cpu-baseline` level (`v1`..`v4`) to the concrete
/// codegen override for a native architecture, per the table in design.md
/// § Multiversioning > `cpu-baseline`. The level is target-agnostic at the
/// surface; its implications are per-arch, and — crucially — land in DIFFERENT
/// override channels:
///
/// * **x86-64:** a concrete LLVM **target-CPU** name (`x86-64` / `x86-64-v2`
///   / `x86-64-v3` / `x86-64-v4` — real LLVM CPU names since LLVM 12), returned
///   as the first element.
/// * **aarch64:** an architecture-version **target-FEATURE** (`+v8.2a` /
///   `+v8.4a` / `+v8.6a`; `v1` = the `armv8-a`/NEON baseline, no extra feature),
///   returned as the second element — there is no `armv8.Na` *CPU* name, the
///   arch version is a feature flag on top of `generic`.
///
/// Returns `(cpu, features)` — exactly one is `Some` on a supported native arch,
/// both `None` on any other target (e.g. wasm, where a CPU baseline is
/// meaningless). Pure data (no LLVM), so it lives in the manifest layer and is
/// unit-tested directly; `arch` is the codegen target architecture
/// (`std::env::consts::ARCH` of the host for a native build).
pub fn cpu_baseline_native_override(
    baseline: &str,
    arch: &str,
) -> (Option<String>, Option<String>) {
    match arch {
        "x86_64" => {
            let cpu = match baseline {
                "v1" => "x86-64",
                "v2" => "x86-64-v2",
                "v3" => "x86-64-v3",
                "v4" => "x86-64-v4",
                _ => return (None, None),
            };
            (Some(cpu.to_string()), None)
        }
        "aarch64" => {
            let feat = match baseline {
                // armv8-a / NEON is the aarch64 floor; no arch-version feature.
                "v1" => return (None, None),
                "v2" => "+v8.2a",
                "v3" => "+v8.4a",
                "v4" => "+v8.6a",
                _ => return (None, None),
            };
            (None, Some(feat.to_string()))
        }
        _ => (None, None),
    }
}

/// Parse the `[toolchain]` table when present. Recognised keys at v1:
/// `wasm-tools` (non-empty string — the exact version the discovered
/// `wasm-tools` binary must report, e.g. `"1.251.0"`), per design.md
/// § Component Model emission. Unknown keys soft-warn (reserved for
/// later external-tool pins, e.g. `wit-bindgen`); a wrong-typed or
/// empty value hard-errors so a typo can't silently drop the pin.
/// Absent table → `None`.
fn parse_toolchain_table(
    path: &Path,
    table: &toml::Table,
    warnings: &mut Vec<ManifestWarning>,
) -> Result<Option<String>, ManifestError> {
    let Some(value) = table.get("toolchain") else {
        return Ok(None);
    };
    let toolchain_table = value
        .as_table()
        .ok_or_else(|| ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: "toolchain".to_string(),
            expected: "a table (e.g. `[toolchain]`)",
        })?;
    let mut wasm_tools = None;
    for (key, val) in toolchain_table {
        match key.as_str() {
            "wasm-tools" => match val {
                toml::Value::String(s) if !s.trim().is_empty() => {
                    wasm_tools = Some(s.trim().to_string());
                }
                _ => {
                    return Err(ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: "toolchain.wasm-tools".to_string(),
                        expected: "a non-empty exact version string (e.g. \"1.251.0\")",
                    });
                }
            },
            other => warnings.push(ManifestWarning {
                line: None,
                message: format!(
                    "unknown key `[toolchain].{other}`{} — ignored in 0.8 (reserved for a later release)",
                    did_you_mean_suffix(other, &["wasm-tools"])
                ),
            }),
        }
    }
    Ok(wasm_tools)
}

/// Parse the `[wasm]` table when present. Recognised keys at v1 (all
/// `--features wasm-threads` tuning knobs — phase-10 wasm-threads entry;
/// design.md § WASM Concurrency Lowering): `pool-size` (positive integer
/// — worker-pool size baked into the glue, overriding the load-time
/// `navigator.hardwareConcurrency` default), `fallback` (bool — `false`
/// makes the glue hard-error instead of console.warn + sequential when
/// SAB is unavailable), and `max-memory-pages` (positive integer —
/// `--max-memory` for the threaded module's shared memory, in 64 KiB
/// pages). Unknown keys soft-warn (reserved for later wasm knobs); a
/// wrong-typed or non-positive value for a known key hard-errors so a
/// typo can't silently drop the override. Absent table → all `None`.
/// The `[wasm]` table's parsed knobs: `(pool_size, fallback,
/// max_memory_pages)`. A named alias mainly for clippy's
/// type-complexity ceiling — the tuple is consumed immediately at the
/// single `parse_manifest` call site.
type WasmTableKnobs = (Option<u32>, Option<bool>, Option<u32>);

fn parse_wasm_table(
    path: &Path,
    table: &toml::Table,
    warnings: &mut Vec<ManifestWarning>,
) -> Result<WasmTableKnobs, ManifestError> {
    let Some(value) = table.get("wasm") else {
        return Ok((None, None, None));
    };
    let wasm_table = value
        .as_table()
        .ok_or_else(|| ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: "wasm".to_string(),
            expected: "a table (e.g. `[wasm]`)",
        })?;
    let mut pool_size = None;
    let mut fallback = None;
    let mut max_memory_pages = None;
    // Shared shape for the two positive-integer keys: TOML integer,
    // in 1..=u32::MAX, hard error otherwise.
    let parse_positive_u32 = |key: &str, val: &toml::Value| -> Result<u32, ManifestError> {
        match val {
            toml::Value::Integer(i) if *i > 0 && *i <= i64::from(u32::MAX) => Ok(*i as u32),
            _ => Err(ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: format!("wasm.{key}"),
                expected: "a positive integer",
            }),
        }
    };
    for (key, val) in wasm_table {
        match key.as_str() {
            "pool-size" => pool_size = Some(parse_positive_u32("pool-size", val)?),
            "fallback" => match val {
                toml::Value::Boolean(b) => fallback = Some(*b),
                _ => {
                    return Err(ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: "wasm.fallback".to_string(),
                        expected: "a boolean (e.g. `fallback = false`)",
                    });
                }
            },
            "max-memory-pages" => {
                max_memory_pages = Some(parse_positive_u32("max-memory-pages", val)?);
            }
            other => warnings.push(ManifestWarning {
                line: None,
                message: format!(
                    "unknown key `[wasm].{other}`{} — ignored in 0.8 (reserved for a later release)",
                    did_you_mean_suffix(other, &["pool-size", "fallback", "max-memory-pages"])
                ),
            }),
        }
    }
    Ok((pool_size, fallback, max_memory_pages))
}

/// Parse the `[lints]` table when present. Recognised keys at v1:
/// `allow_unstable_api` (bool). Unknown keys soft-warn; non-bool
/// values for known keys hard-error so a typo (`= "true"`) doesn't
/// silently no-op. Absent table → `ManifestLints::default()`.
fn parse_lints_table(
    path: &Path,
    table: &toml::Table,
    warnings: &mut Vec<ManifestWarning>,
) -> Result<ManifestLints, ManifestError> {
    let Some(value) = table.get("lints") else {
        return Ok(ManifestLints::default());
    };
    let lints_table = value
        .as_table()
        .ok_or_else(|| ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: "lints".to_string(),
            expected: "a table (e.g. `[lints]`)",
        })?;
    let mut out = ManifestLints::default();
    for (key, val) in lints_table {
        match key.as_str() {
            "allow_unstable_api" => match val {
                toml::Value::Boolean(b) => out.allow_unstable_api = *b,
                _ => {
                    return Err(ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: "lints.allow_unstable_api".to_string(),
                        expected: "a boolean (`true` or `false`)",
                    });
                }
            },
            other => warnings.push(ManifestWarning {
                line: None,
                message: format!(
                    "unknown key `[lints].{other}`{} — ignored in 0.8 (reserved for a later release)",
                    did_you_mean_suffix(other, &["allow_unstable_api"])
                ),
            }),
        }
    }
    Ok(out)
}

/// Parse `[workspace.dependencies]` (when present) into a stable-ordered map.
/// The table sits one level deeper than `[dependencies]` — under the
/// `[workspace]` namespace — but the value-shape grammar is identical, so the
/// dependency-spec parser is reused verbatim. Members reference these entries
/// via `name = { workspace = true }` on their own `[dependencies]`.
/// `[workspace].members`: an array of member directories, relative to the
/// workspace root.
fn parse_workspace_members(path: &Path, table: &toml::Table) -> Result<Vec<String>, ManifestError> {
    let Some(members) = table
        .get("workspace")
        .and_then(|w| w.as_table())
        .and_then(|w| w.get("members"))
    else {
        return Ok(Vec::new());
    };
    let bad = || ManifestError::InvalidFieldType {
        path: path.to_path_buf(),
        key: "workspace.members".to_string(),
        expected: "an array of member directories (e.g. `[\"core\", \"cli\"]`)",
    };
    members
        .as_array()
        .ok_or_else(bad)?
        .iter()
        .map(|m| m.as_str().map(str::to_string).ok_or_else(bad))
        .collect()
}

fn parse_workspace_dependencies(
    path: &Path,
    table: &toml::Table,
    warnings: &mut Vec<ManifestWarning>,
) -> Result<BTreeMap<String, DependencySpec>, ManifestError> {
    let Some(workspace) = table.get("workspace") else {
        return Ok(BTreeMap::new());
    };
    let ws_table = workspace
        .as_table()
        .ok_or_else(|| ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: "workspace".to_string(),
            expected: "a table (e.g. `[workspace]`)",
        })?;
    let Some(deps) = ws_table.get("dependencies") else {
        return Ok(BTreeMap::new());
    };
    let deps_table = deps
        .as_table()
        .ok_or_else(|| ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: "workspace.dependencies".to_string(),
            expected: "a table (e.g. `[workspace.dependencies]`)",
        })?;
    let mut out = BTreeMap::new();
    for (name, raw) in deps_table {
        let spec = parse_dependency_value(path, "workspace.dependencies", name, raw, warnings)?;
        // Workspace = true is meaningless inside [workspace.dependencies]
        // (the entry is itself a workspace declaration). Reject so a user
        // doesn't write a recursive `workspace = true` inside the workspace
        // root and confuse themselves.
        if matches!(spec, DependencySpec::Workspace) {
            return Err(ManifestError::InvalidDependencySpec {
                path: path.to_path_buf(),
                table: "workspace.dependencies",
                name: name.clone(),
                message: "`workspace = true` inside `[workspace.dependencies]` is meaningless — \
                          the entry itself is the workspace declaration"
                    .to_string(),
            });
        }
        out.insert(name.clone(), spec);
    }
    Ok(out)
}

/// Type alias for the three per-triple maps `parse_target_tables`
/// returns — `target -> dependencies`, `target -> dev-dependencies`,
/// `target -> profile`. The alias keeps the function signature within
/// clippy's `type_complexity` threshold without obscuring the shape
/// (the field declarations on `Manifest` document the intent).
type TargetTables = (
    BTreeMap<String, BTreeMap<String, DependencySpec>>,
    BTreeMap<String, BTreeMap<String, DependencySpec>>,
    BTreeMap<String, CompileProfile>,
);

/// Parse the `[target.<triple>]` namespace into three stable-ordered maps:
/// `target -> dependencies`, `target -> dev-dependencies`, and
/// `target -> profile`. Recognized sub-keys inside each triple are
/// `dependencies`, `dev-dependencies`, and `profile`; anything else soft-
/// warns so typos surface without rejecting the build. Each sub-table is
/// parsed with the same vocabulary as the top-level `[dependencies]` /
/// `[dev-dependencies]` / `[package].profile` tables — the dispatch is
/// purely "scope by target triple", not a new shape.
fn parse_target_tables(
    path: &Path,
    table: &toml::Table,
    warnings: &mut Vec<ManifestWarning>,
) -> Result<TargetTables, ManifestError> {
    let mut deps_per_target: BTreeMap<String, BTreeMap<String, DependencySpec>> = BTreeMap::new();
    let mut dev_deps_per_target: BTreeMap<String, BTreeMap<String, DependencySpec>> =
        BTreeMap::new();
    let mut profile_per_target: BTreeMap<String, CompileProfile> = BTreeMap::new();

    let Some(value) = table.get("target") else {
        return Ok((deps_per_target, dev_deps_per_target, profile_per_target));
    };
    let target_table = value
        .as_table()
        .ok_or_else(|| ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: "target".to_string(),
            expected: "a table (e.g. `[target.\"x86_64-apple-darwin\"]`)",
        })?;

    for (triple, raw) in target_table {
        let triple_table = raw
            .as_table()
            .ok_or_else(|| ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: format!("target.{triple}"),
                expected: "a table (e.g. `[target.\"x86_64-apple-darwin\"]`)",
            })?;

        for key in triple_table.keys() {
            if !matches!(
                key.as_str(),
                "dependencies" | "dev-dependencies" | "profile"
            ) {
                warnings.push(ManifestWarning {
                    line: None,
                    message: format!(
                        "unknown key `[target.{triple}].{key}`{} — ignored in 0.8 (recognized: dependencies, dev-dependencies, profile)",
                            did_you_mean_suffix(key, &["dependencies", "dev-dependencies", "profile"])
                    ),
                });
            }
        }

        if let Some(deps_value) = triple_table.get("dependencies") {
            let deps_inner =
                deps_value
                    .as_table()
                    .ok_or_else(|| ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: format!("target.{triple}.dependencies"),
                        expected: "a table (e.g. `[target.\"x86_64-apple-darwin\".dependencies]`)",
                    })?;
            let mut out = BTreeMap::new();
            for (name, raw_dep) in deps_inner {
                let spec =
                    parse_dependency_value(path, "target.dependencies", name, raw_dep, warnings)?;
                out.insert(name.clone(), spec);
            }
            if !out.is_empty() {
                deps_per_target.insert(triple.clone(), out);
            }
        }

        if let Some(dev_value) = triple_table.get("dev-dependencies") {
            let dev_inner =
                dev_value
                    .as_table()
                    .ok_or_else(|| ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: format!("target.{triple}.dev-dependencies"),
                        expected:
                            "a table (e.g. `[target.\"x86_64-apple-darwin\".dev-dependencies]`)",
                    })?;
            let mut out = BTreeMap::new();
            for (name, raw_dep) in dev_inner {
                let spec = parse_dependency_value(
                    path,
                    "target.dev-dependencies",
                    name,
                    raw_dep,
                    warnings,
                )?;
                out.insert(name.clone(), spec);
            }
            if !out.is_empty() {
                dev_deps_per_target.insert(triple.clone(), out);
            }
        }

        if let Some(profile_value) = triple_table.get("profile") {
            let s = match profile_value {
                toml::Value::String(s) => s,
                _ => {
                    return Err(ManifestError::InvalidFieldType {
                        path: path.to_path_buf(),
                        key: format!("target.{triple}.profile"),
                        expected: "a string (\"default\", \"embedded\", or \"kernel\")",
                    });
                }
            };
            let parsed = CompileProfile::parse(s.as_str()).ok_or_else(|| {
                ManifestError::InvalidFieldType {
                    path: path.to_path_buf(),
                    key: format!("target.{triple}.profile"),
                    expected: "one of \"default\", \"embedded\", or \"kernel\"",
                }
            })?;
            profile_per_target.insert(triple.clone(), parsed);
        }
    }

    Ok((deps_per_target, dev_deps_per_target, profile_per_target))
}

/// Parse `[build].target` — the default target triple for `karac build`
/// when `--target` isn't passed. Wrong-type / empty values are hard
/// errors (typos shouldn't silently disable the default); absent is
/// the common case. Other `[build]` keys remain ignored — the v1
/// vocabulary is intentionally narrow until a follow-up entry widens it.
fn parse_build_default_target(
    path: &Path,
    table: &toml::Table,
) -> Result<Option<String>, ManifestError> {
    let Some(build_value) = table.get("build") else {
        return Ok(None);
    };
    let build_table = build_value
        .as_table()
        .ok_or_else(|| ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: "build".to_string(),
            expected: "a table (e.g. `[build]`)",
        })?;
    let Some(target_value) = build_table.get("target") else {
        return Ok(None);
    };
    let s = match target_value {
        toml::Value::String(s) => s,
        _ => {
            return Err(ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: "build.target".to_string(),
                expected: "a string target triple (e.g. \"x86_64-apple-darwin\")",
            });
        }
    };
    if s.trim().is_empty() {
        return Err(ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: "build.target".to_string(),
            expected: "a non-empty target triple string",
        });
    }
    Ok(Some(s.clone()))
}

/// Parse `[build].targets` — the package's declared v1 compilation
/// targets, the trigger for `karac check` multi-target verification
/// (design.md § Cross-target Compilation > `karac check` Under
/// Multiple Targets). Every entry must name a member of the closed v1
/// set (`target::V1_TARGETS`); unknown names and duplicates are hard
/// errors — a soft-warn-and-ignore posture would let a typo silently
/// drop a target from a CI verification matrix, which is exactly the
/// failure the field exists to prevent. Absent is the common case
/// (single-target package, checked under `native`).
fn parse_build_targets(path: &Path, table: &toml::Table) -> Result<Vec<String>, ManifestError> {
    let Some(build_value) = table.get("build") else {
        return Ok(Vec::new());
    };
    // Wrong-shaped `[build]` is already rejected by
    // `parse_build_default_target`; a non-table here is unreachable in
    // practice but kept total for call-order independence.
    let Some(build_table) = build_value.as_table() else {
        return Ok(Vec::new());
    };
    let Some(targets_value) = build_table.get("targets") else {
        return Ok(Vec::new());
    };
    let toml::Value::Array(entries) = targets_value else {
        return Err(ManifestError::InvalidBuildTargets {
            path: path.to_path_buf(),
            message: "must be an array of target names (e.g. [\"native\", \"wasm_wasi\"])"
                .to_string(),
        });
    };
    // An empty list names no target to check or build; leaving it out is
    // how a package says "the host" (review-thread ruling 2026-11-21,
    // B-2026-11-22-34).
    if entries.is_empty() {
        return Err(ManifestError::InvalidBuildTargets {
            path: path.to_path_buf(),
            message: format!(
                "is empty; name at least one target ({}), or leave the key out to build for the host",
                crate::target::ALL_CHECK_TARGETS.join(", "),
            ),
        });
    }
    let mut out: Vec<String> = Vec::new();
    for entry in entries {
        let toml::Value::String(name) = entry else {
            return Err(ManifestError::InvalidBuildTargets {
                path: path.to_path_buf(),
                message: format!(
                    "entries must be strings naming targets ({})",
                    crate::target::ALL_CHECK_TARGETS.join(", "),
                ),
            });
        };
        // design.md § 16 closes the v1 set at `native` and `wasm_wasi`:
        // `wasm_browser` and `gpu` are later tracks, which `karac build`
        // refuses, so a matrix naming them is refused here rather than
        // checked green and then unbuildable (B-2026-11-15-54).
        if let Some(track) = crate::target::later_track(name) {
            return Err(ManifestError::InvalidBuildTargets {
                path: path.to_path_buf(),
                message: format!(
                    "target '{name}' is not in v1 ({track}; design.md § 16). Valid targets: {}",
                    crate::target::ALL_CHECK_TARGETS.join(", "),
                ),
            });
        }
        if !crate::target::is_v1_target_name(name) {
            return Err(ManifestError::InvalidBuildTargets {
                path: path.to_path_buf(),
                message: format!(
                    "unknown target '{}'. Valid targets: {}",
                    name,
                    crate::target::ALL_CHECK_TARGETS.join(", "),
                ),
            });
        }
        if out.iter().any(|t| t == name) {
            return Err(ManifestError::InvalidBuildTargets {
                path: path.to_path_buf(),
                message: format!("duplicate target '{name}'"),
            });
        }
        out.push(name.clone());
    }
    Ok(out)
}

/// Parse `[build].registry-proxy` — a per-project registry proxy URL
/// (registry-proxy follow-up (g)). Lets a package pin its mirror in the
/// manifest instead of relying on a per-shell `KARAC_REGISTRY_PROXY`
/// export. Must be a non-empty `http://` / `https://` string; a wrong
/// type, an empty value, or a non-HTTP scheme is a hard error rather than
/// a silent drop, so a typo surfaces instead of quietly falling back to
/// the default proxy. Absent is the common case. Resolution precedence
/// against the env var + default lives in
/// [`crate::registry_proxy::ProxyConfig::resolve`].
fn parse_build_registry_proxy(
    path: &Path,
    table: &toml::Table,
) -> Result<Option<String>, ManifestError> {
    parse_build_http_url_key(
        path,
        table,
        "registry-proxy",
        "a proxy URL string (e.g. \"https://proxy.example/\")",
        "a non-empty proxy URL string",
    )
}

/// Parse `[build].registry` — a per-project *direct* upstream registry URL
/// (registry-proxy follow-ups (j)/(k), direct-from-source). Lets a package
/// pin the registry it fetches from under `--no-proxy` in the manifest
/// instead of relying on a per-shell `KARAC_REGISTRY_URL` export. Same
/// validation shape as `[build].registry-proxy`: a non-empty `http(s)://`
/// string, else a hard error so a typo surfaces. Absent is the common case.
/// Resolution precedence against the env var lives in
/// [`crate::registry_proxy::resolve_direct_registry_url`].
fn parse_build_registry(path: &Path, table: &toml::Table) -> Result<Option<String>, ManifestError> {
    parse_build_http_url_key(
        path,
        table,
        "registry",
        "a registry URL string (e.g. \"https://registry.example/\")",
        "a non-empty registry URL string",
    )
}

/// Shared parser for a `[build].<key>` value that must be a non-empty
/// `http://` / `https://` string — the common shape of `registry-proxy` and
/// `registry`. A wrong type, an empty value, or a non-HTTP scheme is a hard
/// error (keyed `build.<key>`) rather than a silent drop, so a typo surfaces
/// instead of quietly falling back to the default / to warn-and-continue.
fn parse_build_http_url_key(
    path: &Path,
    table: &toml::Table,
    key: &str,
    wrong_type_expected: &'static str,
    empty_expected: &'static str,
) -> Result<Option<String>, ManifestError> {
    let Some(build_value) = table.get("build") else {
        return Ok(None);
    };
    // A non-table `[build]` is already rejected by
    // `parse_build_default_target`; stay total for call-order independence.
    let Some(build_table) = build_value.as_table() else {
        return Ok(None);
    };
    let Some(value) = build_table.get(key) else {
        return Ok(None);
    };
    let full_key = format!("build.{key}");
    let toml::Value::String(s) = value else {
        return Err(ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: full_key,
            expected: wrong_type_expected,
        });
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: full_key,
            expected: empty_expected,
        });
    }
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: full_key,
            expected: "a URL starting with http:// or https://",
        });
    }
    Ok(Some(trimmed.to_string()))
}

/// Merge `[target.<triple>]` overlays onto a manifest for the given
/// active target. Returns a copy of `manifest` with:
///
/// - `dependencies` extended by `target_dependencies[triple]`
/// - `dev_dependencies` extended by `target_dev_dependencies[triple]`
/// - `profile` overridden by `target_profile_overrides[triple]` (if set)
///
/// A dep that appears in both the base table and the per-target overlay
/// is replaced by the overlay entry — the target-specific spec wins, on
/// the same "more specific = later, wins" principle Cargo uses. Profile
/// overlay is wholesale replacement (the override is itself the new
/// profile).
///
/// `active_target = None` is a no-op — the same manifest is returned
/// unchanged. Callers that want the host triple as a fallback should
/// supply it explicitly (e.g. `build_cache::host_target_triple()`).
pub fn merge_target_overlay(manifest: &Manifest, active_target: Option<&str>) -> Manifest {
    let mut merged = manifest.clone();
    let Some(triple) = active_target else {
        return merged;
    };
    if let Some(overlay) = manifest.target_dependencies.get(triple) {
        for (name, spec) in overlay {
            merged.dependencies.insert(name.clone(), spec.clone());
        }
    }
    if let Some(overlay) = manifest.target_dev_dependencies.get(triple) {
        for (name, spec) in overlay {
            merged.dev_dependencies.insert(name.clone(), spec.clone());
        }
    }
    if let Some(override_profile) = manifest.target_profile_overrides.get(triple) {
        merged.profile = *override_profile;
        // Keep the knob carrier's active profile aligned with the override so
        // the moot-flag scaffold and downstream knob consumers see the
        // effective per-target profile, not the base one.
        merged.profile_config.profile = *override_profile;
    }
    merged
}

/// Parse `[dependencies]` or `[dev-dependencies]` into a stable-ordered map.
/// The `table_name` parameter selects which TOML table to look at and feeds
/// into diagnostic messages. Unknown-key soft warnings inside a dep entry
/// append to `warnings` so the CLI surfaces them alongside `[package]` notices.
fn parse_dependencies_table(
    path: &Path,
    table: &toml::Table,
    table_name: &'static str,
    warnings: &mut Vec<ManifestWarning>,
) -> Result<BTreeMap<String, DependencySpec>, ManifestError> {
    let Some(value) = table.get(table_name) else {
        return Ok(BTreeMap::new());
    };
    let deps_table = value
        .as_table()
        .ok_or_else(|| ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: table_name.to_string(),
            expected: "a table (e.g. `[dependencies]`)",
        })?;
    let mut out = BTreeMap::new();
    for (name, raw) in deps_table {
        let spec = parse_dependency_value(path, table_name, name, raw, warnings)?;
        out.insert(name.clone(), spec);
    }
    Ok(out)
}

/// The import name a package name maps to when nothing renames it: each `-`
/// becomes `_`, since a path segment may not contain `-` (design.md §
/// Packages and manifests). `kara-data` is imported from `kara_data`.
pub fn default_import_name(package_name: &str) -> String {
    package_name.replace('-', "_")
}

impl Manifest {
    /// The import name dependents use for this package when they declare no
    /// `alias`: `[package].import`, else the name with `-` mapped to `_`.
    pub fn import_name(&self) -> String {
        self.import
            .clone()
            .unwrap_or_else(|| default_import_name(&self.name))
    }

    /// The import name this package writes for its dependency `dep`: its
    /// `alias`, else `declared` (the dependency's own `[package].import`),
    /// else `dep` with `-` mapped to `_`. Dev-dependencies' aliases count.
    /// Every package this manifest names as a dependency anywhere:
    /// `[dependencies]`, `[dev-dependencies]` and their per-target
    /// overlays. A package may import exactly these (B-2026-11-17-38).
    pub fn every_declared_dependency(&self) -> std::collections::BTreeSet<&str> {
        self.dependencies
            .keys()
            .chain(self.dev_dependencies.keys())
            .chain(self.target_dependencies.values().flat_map(|m| m.keys()))
            .chain(self.target_dev_dependencies.values().flat_map(|m| m.keys()))
            .map(String::as_str)
            .collect()
    }

    pub fn import_name_for_dependency(&self, dep: &str, declared: Option<&str>) -> String {
        self.dependency_aliases
            .get(dep)
            .or_else(|| self.dev_dependency_aliases.get(dep))
            .cloned()
            .or_else(|| declared.map(str::to_string))
            .unwrap_or_else(|| default_import_name(dep))
    }
}

/// A package name close to `value` that `[package].name` accepts: letters,
/// digits, `_` and `-` kept, anything else read as `_`, a leading digit
/// prefixed, and a keyword suffixed with `_pkg`.
fn suggest_package_name(value: &str) -> String {
    let mut out: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
        out.insert(0, 'p');
    }
    if !is_import_identifier(&out.replace('-', "_")) {
        out.push_str("_pkg");
    }
    out
}

/// `true` when `s` lexes as exactly one plain identifier: no keyword, no
/// `-`, no `r#` escape. An import name is a path segment, so it must be one.
fn is_import_identifier(s: &str) -> bool {
    let tokens = crate::tokenize(s);
    matches!(
        tokens.as_slice(),
        [first, last]
            if matches!(&first.token, crate::token::Token::Identifier { raw: false, .. })
                && matches!(last.token, crate::token::Token::EOF)
                && first.span.offset == 0
                && first.span.length == s.len()
    )
}

/// Collect `alias = "..."` from the inline-table entries of `[table_name]`.
/// Shape errors in the rest of each entry are `parse_dependencies_table`'s.
fn parse_dependency_aliases(
    path: &Path,
    table: &toml::Table,
    table_name: &'static str,
) -> Result<BTreeMap<String, String>, ManifestError> {
    let mut out = BTreeMap::new();
    let Some(deps) = table.get(table_name).and_then(|v| v.as_table()) else {
        return Ok(out);
    };
    for (name, raw) in deps {
        let Some(alias) = raw.as_table().and_then(|t| t.get("alias")) else {
            continue;
        };
        match alias {
            toml::Value::String(a) if is_import_identifier(a) => {
                out.insert(name.clone(), a.clone());
            }
            _ => {
                return Err(ManifestError::InvalidDependencySpec {
                    path: path.to_path_buf(),
                    table: table_name,
                    name: name.clone(),
                    message: "`alias` must be an identifier string (e.g. `alias = \"db_ext\"`)"
                        .to_string(),
                });
            }
        }
    }
    Ok(out)
}

/// Two dependencies may not claim one import name: `kara-data` and
/// `kara_data` both map to `kara_data` unless an `alias` separates them.
/// Checked over `[dependencies]` and `[dev-dependencies]` together, since a
/// test build sees both. (A dependency's own `[package].import` is not known
/// until its manifest is read; the module loader checks that case.)
fn check_import_name_collisions(
    path: &Path,
    deps: &BTreeMap<String, DependencySpec>,
    aliases: &BTreeMap<String, String>,
    dev_deps: &BTreeMap<String, DependencySpec>,
    dev_aliases: &BTreeMap<String, String>,
) -> Result<(), ManifestError> {
    let mut claimed: BTreeMap<String, &str> = BTreeMap::new();
    let tables = [
        ("dependencies", deps, aliases),
        ("dev-dependencies", dev_deps, dev_aliases),
    ];
    for (table, entries, table_aliases) in tables {
        for name in entries.keys() {
            let import = table_aliases
                .get(name)
                .cloned()
                .unwrap_or_else(|| default_import_name(name));
            if let Some(other) = claimed.get(&import) {
                if *other == name.as_str() {
                    continue; // the same package in both tables
                }
                return Err(ManifestError::InvalidDependencySpec {
                    path: path.to_path_buf(),
                    table,
                    name: name.clone(),
                    message: format!(
                        "`{other}` and `{name}` both claim the import name `{import}`; give one of them an `alias`"
                    ),
                });
            }
            claimed.insert(import, name.as_str());
        }
    }
    Ok(())
}

fn parse_dependency_value(
    path: &Path,
    table: &'static str,
    name: &str,
    value: &toml::Value,
    warnings: &mut Vec<ManifestWarning>,
) -> Result<DependencySpec, ManifestError> {
    let invalid = |message: String| ManifestError::InvalidDependencySpec {
        path: path.to_path_buf(),
        table,
        name: name.to_string(),
        message,
    };

    match value {
        toml::Value::String(version) => {
            let trimmed = version.trim();
            if trimmed.is_empty() {
                return Err(invalid(
                    "version constraint is empty — use a non-empty semver string (e.g. \"1.0\")"
                        .to_string(),
                ));
            }
            let req = parse_version_req(version, &invalid)?;
            Ok(DependencySpec::Registry { version: req })
        }
        toml::Value::Table(entry) => {
            parse_dependency_inline_table(path, table, name, entry, warnings, &invalid)
        }
        _ => Err(invalid(
            "expected a version string or an inline table (e.g. `{ version = \"1.0\" }` or \
             `{ path = \"../foo\" }`)"
                .to_string(),
        )),
    }
}

/// Parse a Cargo-style semver constraint string into a `VersionReq`. The
/// `semver` crate accepts the same syntax Cargo uses (bare `"1.2"` → `^1.2.0`;
/// `"=1.2.3"` exact; `">=1.0, <1.5"` range; `"*"` wildcard); any malformed
/// form lands here as a focused `InvalidDependencySpec` diagnostic naming the
/// offending input and the parser's failure message.
fn parse_version_req(
    raw: &str,
    invalid: &dyn Fn(String) -> ManifestError,
) -> Result<semver::VersionReq, ManifestError> {
    semver::VersionReq::parse(raw).map_err(|e| {
        invalid(format!(
            "version constraint `{raw}` is not a valid semver requirement: {e}"
        ))
    })
}

fn parse_dependency_inline_table(
    _path: &Path,
    table: &'static str,
    name: &str,
    entry: &toml::Table,
    warnings: &mut Vec<ManifestWarning>,
    invalid: &dyn Fn(String) -> ManifestError,
) -> Result<DependencySpec, ManifestError> {
    // Soft-warn on unknown keys so typos surface without blocking the build.
    for key in entry.keys() {
        if KNOWN_DEPENDENCY_KEYS.contains(&key.as_str()) {
            continue;
        }
        warnings.push(ManifestWarning {
            line: None,
            message: format!(
                "unknown key `[{table}].{name}.{key}`{} — ignored in 0.8",
                did_you_mean_suffix(key, KNOWN_DEPENDENCY_KEYS)
            ),
        });
    }

    // `workspace = true` is the workspace-inheritance form. Only `true` is
    // legal (per design.md § Package System > Workspaces) and it cannot be
    // combined with another source key — the workspace root is the source.
    if let Some(ws) = entry.get("workspace") {
        let toml::Value::Boolean(true) = ws else {
            return Err(invalid(
                "`workspace` must be the literal value `true`".to_string(),
            ));
        };
        for forbidden in ["version", "path", "git", "branch", "tag", "rev"] {
            if entry.contains_key(forbidden) {
                return Err(invalid(format!(
                    "`workspace = true` cannot be combined with `{forbidden}` — the workspace root is the source"
                )));
            }
        }
        return Ok(DependencySpec::Workspace);
    }

    let get_string = |key: &'static str| -> Result<Option<String>, ManifestError> {
        match entry.get(key) {
            None => Ok(None),
            Some(toml::Value::String(s)) => {
                if s.trim().is_empty() {
                    Err(invalid(format!(
                        "`{key}` is empty — provide a non-empty string"
                    )))
                } else {
                    Ok(Some(s.clone()))
                }
            }
            Some(_) => Err(invalid(format!("`{key}` must be a string"))),
        }
    };

    let version_raw = get_string("version")?;
    let version = match version_raw {
        Some(s) => Some(parse_version_req(&s, invalid)?),
        None => None,
    };
    let path_field = get_string("path")?;
    let git = get_string("git")?;
    let branch = get_string("branch")?;
    let tag = get_string("tag")?;
    let rev = get_string("rev")?;

    // Mutual-exclusion: path vs git.
    if path_field.is_some() && git.is_some() {
        return Err(invalid(
            "`path` and `git` are mutually exclusive — pick one source".to_string(),
        ));
    }

    // Refs (branch/tag/rev) only apply to git deps and at most one is allowed.
    let ref_count = [&branch, &tag, &rev].iter().filter(|r| r.is_some()).count();
    if ref_count > 1 {
        return Err(invalid(
            "at most one of `branch`, `tag`, `rev` may be set".to_string(),
        ));
    }
    if ref_count > 0 && git.is_none() {
        return Err(invalid(
            "`branch` / `tag` / `rev` are only valid on a git dependency".to_string(),
        ));
    }

    if let Some(url) = git {
        let reference = if let Some(b) = branch {
            Some(GitRef::Branch(b))
        } else if let Some(t) = tag {
            Some(GitRef::Tag(t))
        } else {
            rev.map(GitRef::Rev)
        };
        return Ok(DependencySpec::Git {
            url,
            reference,
            version,
        });
    }

    if let Some(p) = path_field {
        return Ok(DependencySpec::Path {
            path: PathBuf::from(p),
            version,
        });
    }

    // Neither path nor git — must be a registry entry, which requires `version`.
    match version {
        Some(v) => Ok(DependencySpec::Registry { version: v }),
        None => Err(invalid(
            "missing required field — provide `version`, `path`, or `git`".to_string(),
        )),
    }
}

/// Parse the optional `[test.resources]` sub-table — `karac test` uses these
/// shell commands (when present) instead of the env-var probe to decide
/// whether a `#[test(requires: [...])]` resource is healthy. Wrong shapes
/// (the `[test]` parent isn't a table, `resources` isn't a table, or a value
/// isn't a string) are hard errors so typos in the manifest surface
/// immediately rather than silently disabling the override.
fn parse_test_resources(
    path: &Path,
    table: &toml::Table,
) -> Result<BTreeMap<String, String>, ManifestError> {
    let Some(test_value) = table.get("test") else {
        return Ok(BTreeMap::new());
    };
    let test_table = test_value
        .as_table()
        .ok_or_else(|| ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: "test".to_string(),
            expected: "a table (e.g. `[test]`)",
        })?;
    let Some(resources_value) = test_table.get("resources") else {
        return Ok(BTreeMap::new());
    };
    let resources_table =
        resources_value
            .as_table()
            .ok_or_else(|| ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: "test.resources".to_string(),
                expected: "a table (e.g. `[test.resources]`)",
            })?;
    let mut out = BTreeMap::new();
    for (key, value) in resources_table {
        match value {
            toml::Value::String(s) => {
                out.insert(key.clone(), s.clone());
            }
            _ => {
                return Err(ManifestError::InvalidTestResource {
                    path: path.to_path_buf(),
                    key: key.clone(),
                    expected: "a string (the shell command that probes the resource)",
                });
            }
        }
    }
    Ok(out)
}

/// Parse the optional `[test].timeout_seconds = N` key — `karac test` uses it
/// as the package-wide per-test timeout default (phase-7 line 847 sub-step 2).
/// Numeric, no unit suffix (seconds); must be a positive integer. Wrong
/// shapes (the `[test]` parent isn't a table, the value isn't an integer, or
/// the integer is `<= 0`) are hard errors so a manifest typo surfaces
/// immediately rather than silently falling back to the env-var / 30 s
/// default. Returns `None` when the key (or the `[test]` table) is absent.
fn parse_test_timeout_seconds(
    path: &Path,
    table: &toml::Table,
) -> Result<Option<u64>, ManifestError> {
    let Some(test_value) = table.get("test") else {
        return Ok(None);
    };
    let test_table = test_value
        .as_table()
        .ok_or_else(|| ManifestError::InvalidFieldType {
            path: path.to_path_buf(),
            key: "test".to_string(),
            expected: "a table (e.g. `[test]`)",
        })?;
    let Some(value) = test_table.get("timeout_seconds") else {
        return Ok(None);
    };
    let n =
        value
            .as_integer()
            .filter(|n| *n > 0)
            .ok_or_else(|| ManifestError::InvalidFieldType {
                path: path.to_path_buf(),
                key: "test.timeout_seconds".to_string(),
                expected: "a positive integer (seconds)",
            })?;
    Ok(Some(n as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p() -> PathBuf {
        PathBuf::from("kara.toml")
    }

    /// Terse `VersionReq` construction for assertions. Test failures from a
    /// bad literal would surface as a panic on the next line so a `.unwrap()`
    /// here is fine — these strings are owned by the test source.
    fn req(s: &str) -> semver::VersionReq {
        semver::VersionReq::parse(s).unwrap()
    }

    #[test]
    fn parses_minimum_manifest() {
        let src = r#"[package]
name = "hello"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.name, "hello");
        assert_eq!(m.edition, DEFAULT_EDITION);
        assert!(m.warnings.is_empty());
    }

    #[test]
    fn parses_name_and_edition() {
        let src = r#"[package]
name = "hello"
edition = "2026"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.name, "hello");
        assert_eq!(m.edition, "2026");
    }

    #[test]
    fn ignored_sections_do_not_break_parse() {
        let src = r#"[package]
name = "hello"

[dependencies]
http = "1.2"
json = { version = "0.8", git = "https://example.com/json-kara" }

[dev-dependencies]
proptest = "0.4"

[build]
target = "x86_64-linux"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.name, "hello");
        // `[dependencies]`, `[dev-dependencies]` are structurally captured
        // and `[build].target` is captured as build_default_target (line
        // 882) — well-formed entries emit no warnings.
        assert!(m.warnings.is_empty());
        assert_eq!(m.build_default_target.as_deref(), Some("x86_64-linux"));
    }

    #[test]
    fn unknown_package_key_soft_warns() {
        let src = r#"[package]
name = "hello"
homepage = "https://example.com"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.name, "hello");
        assert_eq!(m.warnings.len(), 1);
        assert!(m.warnings[0].message.contains("homepage"));
    }

    #[test]
    fn mistyped_package_key_names_the_candidate() {
        let src = "[package]\nname = \"hello\"\nversoin = \"0.1.0\"\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.warnings.len(), 1);
        assert!(
            m.warnings[0]
                .message
                .contains("unknown key `[package].versoin`; did you mean 'version'?"),
            "got: {}",
            m.warnings[0].message
        );
    }

    #[test]
    fn mistyped_top_level_table_names_the_candidate() {
        let src = "[package]\nname = \"hello\"\n[dependecies]\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert!(
            m.warnings.iter().any(|w| w
                .message
                .contains("unknown table `[dependecies]`; did you mean 'dependencies'?")),
            "got: {:?}",
            m.warnings
        );
    }

    #[test]
    fn far_package_key_gets_no_suggestion() {
        let src = "[package]\nname = \"hello\"\nhomepage = \"https://example.com\"\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.warnings.len(), 1);
        assert!(
            !m.warnings[0].message.contains("did you mean"),
            "got: {}",
            m.warnings[0].message
        );
    }

    #[test]
    fn mistyped_table_keys_name_the_candidate() {
        let src = "[package]\nname = \"hello\"\n[link]\nlib = [\"m\"]\n[lib]\ncrate-tyep = \"staticlib\"\n[dependencies]\nfoo = { version = \"1.0\", versoin = \"1.0\" }\n";
        let m = parse_manifest(&p(), src).unwrap();
        for want in [
            "unknown key `[link].lib`; did you mean 'libs'?",
            "unknown key `[lib].crate-tyep`; did you mean 'crate-type'?",
            "unknown key `[dependencies].foo.versoin`; did you mean 'version'?",
        ] {
            assert!(
                m.warnings.iter().any(|w| w.message.contains(want)),
                "missing {want:?} in {:?}",
                m.warnings
            );
        }
    }

    #[test]
    fn mistyped_profile_keys_name_accepted_candidates() {
        let src = "[package]\nname = \"hello\"\n[profile]\npanic_on_alloc_failur = true\n[profile.release]\nruntime_debug_metadat = true\n";
        let m = parse_manifest(&p(), src).unwrap();
        for want in [
            "did you mean 'panic_on_alloc_failure'?",
            "did you mean 'runtime_debug_metadata'?",
        ] {
            assert!(
                m.warnings.iter().any(|w| w.message.contains(want)),
                "missing {want:?} in {:?}",
                m.warnings
            );
        }
    }

    #[test]
    fn legacy_release_does_not_suggest_runtime_debug_metadata() {
        let src = "[package]\nname = \"hello\"\n[release]\nruntime_debug_metadat = true\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert!(
            !m.warnings
                .iter()
                .any(|w| w.message.contains("did you mean 'runtime_debug_metadata'")),
            "got: {:?}",
            m.warnings
        );
    }

    #[test]
    fn version_and_authors_parse_silently() {
        let src = r#"[package]
name = "hello"
version = "0.1.0"
authors = ["alice"]
edition = "2026"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.name, "hello");
        assert_eq!(m.edition, "2026");
        assert!(
            m.warnings.is_empty(),
            "canonical scaffolded manifest must not warn: {:?}",
            m.warnings,
        );
    }

    #[test]
    fn missing_package_section_errors() {
        let src = r#"[dependencies]
http = "1.2"
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        assert!(matches!(err, ManifestError::MissingPackageSection { .. }));
    }

    #[test]
    fn missing_name_errors() {
        let src = r#"[package]
edition = "2026"
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        assert!(matches!(err, ManifestError::MissingPackageName { .. }));
    }

    #[test]
    fn empty_name_errors() {
        let src = r#"[package]
name = ""
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        assert!(matches!(err, ManifestError::InvalidPackageName { .. }));
    }

    #[test]
    fn wrong_name_type_errors() {
        let src = r#"[package]
name = 42
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => assert_eq!(key, "name"),
            other => panic!("expected InvalidFieldType, got {other:?}"),
        }
    }

    #[test]
    fn unknown_edition_errors() {
        let src = r#"[package]
name = "hello"
edition = "1999"
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        assert!(matches!(err, ManifestError::UnknownEdition { .. }));
    }

    #[test]
    fn invalid_toml_is_hard_error() {
        let src = "[[[not valid toml";
        let err = parse_manifest(&p(), src).unwrap_err();
        assert!(matches!(err, ManifestError::InvalidToml { .. }));
    }

    #[test]
    fn not_inside_kara_project_has_e0227() {
        let err = ManifestError::NotInsideKaraProject {
            searched_from: PathBuf::from("/tmp/nowhere"),
        };
        assert_eq!(err.code(), Some("E0227"));
    }

    #[test]
    fn no_test_resources_table_yields_empty_map() {
        let src = r#"[package]
name = "hello"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.test_resources.is_empty());
    }

    #[test]
    fn test_resources_table_parses() {
        let src = r#"[package]
name = "hello"

[test.resources]
"db.UserDB" = "pg_isready -d $DATABASE_URL"
"payment.PaymentAPI" = "curl -sf $PAYMENT_API_URL/health"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.test_resources.len(), 2);
        assert_eq!(
            m.test_resources.get("db.UserDB").map(String::as_str),
            Some("pg_isready -d $DATABASE_URL"),
        );
        assert_eq!(
            m.test_resources
                .get("payment.PaymentAPI")
                .map(String::as_str),
            Some("curl -sf $PAYMENT_API_URL/health"),
        );
    }

    #[test]
    fn test_resources_value_must_be_string() {
        let src = r#"[package]
name = "hello"

[test.resources]
"db.UserDB" = 42
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidTestResource { key, .. } => assert_eq!(key, "db.UserDB"),
            other => panic!("expected InvalidTestResource, got {other:?}"),
        }
    }

    // ── [test].timeout_seconds (phase-7 line 847 sub-step 2) ───────

    #[test]
    fn no_test_timeout_seconds_is_none() {
        let src = r#"[package]
name = "hello"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.test_timeout_seconds, None);
    }

    #[test]
    fn test_timeout_seconds_parses() {
        let src = r#"[package]
name = "hello"

[test]
timeout_seconds = 5
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.test_timeout_seconds, Some(5));
    }

    #[test]
    fn test_timeout_seconds_coexists_with_test_resources() {
        // Both live under the same `[test]` table — parsing one must not
        // disturb the other.
        let src = r#"[package]
name = "hello"

[test]
timeout_seconds = 12

[test.resources]
"db.UserDB" = "pg_isready"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.test_timeout_seconds, Some(12));
        assert_eq!(
            m.test_resources.get("db.UserDB").map(String::as_str),
            Some("pg_isready"),
        );
    }

    #[test]
    fn test_timeout_seconds_rejects_non_integer() {
        let src = r#"[package]
name = "hello"

[test]
timeout_seconds = "5"
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => {
                assert_eq!(key, "test.timeout_seconds")
            }
            other => panic!("expected InvalidFieldType, got {other:?}"),
        }
    }

    #[test]
    fn test_timeout_seconds_rejects_zero() {
        let src = r#"[package]
name = "hello"

[test]
timeout_seconds = 0
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => {
                assert_eq!(key, "test.timeout_seconds")
            }
            other => panic!("expected InvalidFieldType, got {other:?}"),
        }
    }

    // ── kara-version MSRV slice 1 (parser-only capture) ────────────

    #[test]
    fn kara_version_absent_is_none() {
        let src = r#"[package]
name = "hello"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.kara_version.is_none());
    }

    #[test]
    fn kara_version_captured_when_present() {
        let src = r#"[package]
name = "hello"
kara-version = "1.0"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.kara_version, Some(req("1.0")));
        // No warning — `kara-version` is a recognised key.
        assert!(m.warnings.is_empty(), "got warnings: {:?}", m.warnings);
    }

    #[test]
    fn kara_version_accepts_semver_triple() {
        let src = r#"[package]
name = "hello"
kara-version = "1.2.3"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.kara_version, Some(req("1.2.3")));
    }

    #[test]
    fn kara_version_accepts_caret_constraint() {
        // Slice 6 lifted the raw string into a VersionReq so the resolver
        // can intersect it against the active toolchain version.
        let src = r#"[package]
name = "hello"
kara-version = "^1.0"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.kara_version, Some(req("^1.0")));
    }

    #[test]
    fn kara_version_malformed_string_is_hard_error() {
        // Slice 6: lifting to VersionReq adds parse-shape validation on
        // top of the existing non-empty / non-whitespace checks.
        let src = r#"[package]
name = "hello"
kara-version = "not-a-version"
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => {
                assert_eq!(key, "kara-version");
            }
            other => panic!("expected InvalidFieldType, got {other:?}"),
        }
    }

    #[test]
    fn kara_version_wrong_type_is_hard_error() {
        let src = r#"[package]
name = "hello"
kara-version = 1.0
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => {
                assert_eq!(key, "kara-version");
            }
            other => panic!("expected InvalidFieldType, got {other:?}"),
        }
    }

    #[test]
    fn kara_version_empty_string_is_hard_error() {
        // Empty version string is meaningless and is more likely a
        // mistake than an intentional "no constraint". Hard-error
        // rather than silently accepting.
        let src = r#"[package]
name = "hello"
kara-version = ""
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => {
                assert_eq!(key, "kara-version");
            }
            other => panic!("expected InvalidFieldType, got {other:?}"),
        }
    }

    #[test]
    fn kara_version_whitespace_only_is_hard_error() {
        let src = r#"[package]
name = "hello"
kara-version = "   "
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => {
                assert_eq!(key, "kara-version");
            }
            other => panic!("expected InvalidFieldType, got {other:?}"),
        }
    }

    // ── PubGrub resolver slice 1: dependency parsing ──────────────

    #[test]
    fn dependencies_absent_yields_empty_map() {
        let src = r#"[package]
name = "hello"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.dependencies.is_empty());
        assert!(m.dev_dependencies.is_empty());
    }

    #[test]
    fn dependency_bare_string_is_registry_shorthand() {
        let src = r#"[package]
name = "hello"

[dependencies]
http = "1.2"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.dependencies.get("http"),
            Some(&DependencySpec::Registry {
                version: req("1.2")
            }),
        );
    }

    #[test]
    fn dependency_inline_table_version_only_is_registry() {
        let src = r#"[package]
name = "hello"

[dependencies]
http = { version = "1.2" }
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.dependencies.get("http"),
            Some(&DependencySpec::Registry {
                version: req("1.2")
            }),
        );
    }

    #[test]
    fn dependency_path_form_parses() {
        let src = r#"[package]
name = "hello"

[dependencies]
logging = { path = "../logging" }
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.dependencies.get("logging"),
            Some(&DependencySpec::Path {
                path: PathBuf::from("../logging"),
                version: None,
            }),
        );
    }

    #[test]
    fn dependency_path_with_version_parses() {
        let src = r#"[package]
name = "hello"

[dependencies]
logging = { path = "../logging", version = "0.2" }
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.dependencies.get("logging"),
            Some(&DependencySpec::Path {
                path: PathBuf::from("../logging"),
                version: Some(req("0.2")),
            }),
        );
    }

    #[test]
    fn dependency_git_no_ref_parses() {
        let src = r#"[package]
name = "hello"

[dependencies]
json = { git = "https://example.com/json-kara" }
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.dependencies.get("json"),
            Some(&DependencySpec::Git {
                url: "https://example.com/json-kara".to_string(),
                reference: None,
                version: None,
            }),
        );
    }

    #[test]
    fn dependency_git_branch_parses() {
        let src = r#"[package]
name = "hello"

[dependencies]
json = { git = "https://example.com/json-kara", branch = "main" }
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.dependencies.get("json"),
            Some(&DependencySpec::Git {
                url: "https://example.com/json-kara".to_string(),
                reference: Some(GitRef::Branch("main".to_string())),
                version: None,
            }),
        );
    }

    #[test]
    fn dependency_git_tag_parses() {
        let src = r#"[package]
name = "hello"

[dependencies]
json = { git = "https://example.com/json-kara", tag = "v1.0" }
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.dependencies.get("json"),
            Some(&DependencySpec::Git {
                url: "https://example.com/json-kara".to_string(),
                reference: Some(GitRef::Tag("v1.0".to_string())),
                version: None,
            }),
        );
    }

    #[test]
    fn dependency_git_rev_parses() {
        let src = r#"[package]
name = "hello"

[dependencies]
json = { git = "https://example.com/json-kara", rev = "abc123" }
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.dependencies.get("json"),
            Some(&DependencySpec::Git {
                url: "https://example.com/json-kara".to_string(),
                reference: Some(GitRef::Rev("abc123".to_string())),
                version: None,
            }),
        );
    }

    #[test]
    fn dependency_git_with_version_parses() {
        // The spec's example: registry version constraint + git as the
        // override fetch source. Captured as Git with a populated `version`.
        let src = r#"[package]
name = "hello"

[dependencies]
json = { version = "0.8", git = "https://example.com/json-kara" }
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.dependencies.get("json"),
            Some(&DependencySpec::Git {
                url: "https://example.com/json-kara".to_string(),
                reference: None,
                version: Some(req("0.8")),
            }),
        );
    }

    #[test]
    fn dev_dependencies_parse_with_same_shape() {
        let src = r#"[package]
name = "hello"

[dev-dependencies]
proptest = "0.4"
mocktest = { path = "../mocktest" }
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.dependencies.is_empty());
        assert_eq!(m.dev_dependencies.len(), 2);
        assert_eq!(
            m.dev_dependencies.get("proptest"),
            Some(&DependencySpec::Registry {
                version: req("0.4")
            }),
        );
        assert_eq!(
            m.dev_dependencies.get("mocktest"),
            Some(&DependencySpec::Path {
                path: PathBuf::from("../mocktest"),
                version: None,
            }),
        );
    }

    #[test]
    fn multiple_dependencies_preserve_sorted_order() {
        // BTreeMap iteration is alphabetic — useful regression pin for the
        // resolver's diagnostic output, which surfaces constraint chains in
        // a deterministic order.
        let src = r#"[package]
name = "hello"

[dependencies]
zebra = "1.0"
alpha = "0.1"
mango = { path = "../mango" }
"#;
        let m = parse_manifest(&p(), src).unwrap();
        let names: Vec<&String> = m.dependencies.keys().collect();
        assert_eq!(names, vec!["alpha", "mango", "zebra"]);
    }

    #[test]
    fn dependency_path_and_git_mutually_exclusive() {
        let src = r#"[package]
name = "hello"

[dependencies]
broken = { path = "../broken", git = "https://example.com/broken" }
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidDependencySpec { name, message, .. } => {
                assert_eq!(name, "broken");
                assert!(
                    message.contains("mutually exclusive"),
                    "expected mutual-exclusion message; got `{message}`",
                );
            }
            other => panic!("expected InvalidDependencySpec, got {other:?}"),
        }
    }

    #[test]
    fn dependency_branch_and_tag_rejected() {
        let src = r#"[package]
name = "hello"

[dependencies]
broken = { git = "https://example.com/broken", branch = "main", tag = "v1.0" }
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidDependencySpec { name, message, .. } => {
                assert_eq!(name, "broken");
                assert!(
                    message.contains("at most one of"),
                    "expected ref-arity message; got `{message}`",
                );
            }
            other => panic!("expected InvalidDependencySpec, got {other:?}"),
        }
    }

    #[test]
    fn dependency_branch_without_git_rejected() {
        let src = r#"[package]
name = "hello"

[dependencies]
broken = { version = "1.0", branch = "main" }
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidDependencySpec { name, message, .. } => {
                assert_eq!(name, "broken");
                assert!(
                    message.contains("only valid on a git dependency"),
                    "expected git-only message; got `{message}`",
                );
            }
            other => panic!("expected InvalidDependencySpec, got {other:?}"),
        }
    }

    #[test]
    fn dependency_missing_source_rejected() {
        let src = r#"[package]
name = "hello"

[dependencies]
broken = { }
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidDependencySpec { name, message, .. } => {
                assert_eq!(name, "broken");
                assert!(
                    message.contains("missing required field"),
                    "expected missing-source message; got `{message}`",
                );
            }
            other => panic!("expected InvalidDependencySpec, got {other:?}"),
        }
    }

    #[test]
    fn dependency_empty_version_rejected() {
        let src = r#"[package]
name = "hello"

[dependencies]
broken = ""
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidDependencySpec { name, message, .. } => {
                assert_eq!(name, "broken");
                assert!(
                    message.contains("empty"),
                    "expected empty-version message; got `{message}`",
                );
            }
            other => panic!("expected InvalidDependencySpec, got {other:?}"),
        }
    }

    #[test]
    fn dependency_wrong_value_type_rejected() {
        let src = r#"[package]
name = "hello"

[dependencies]
broken = 42
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidDependencySpec { name, message, .. } => {
                assert_eq!(name, "broken");
                assert!(
                    message.contains("version string or an inline table"),
                    "expected wrong-shape message; got `{message}`",
                );
            }
            other => panic!("expected InvalidDependencySpec, got {other:?}"),
        }
    }

    #[test]
    fn dependency_version_field_wrong_type_rejected() {
        let src = r#"[package]
name = "hello"

[dependencies]
broken = { version = 42 }
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidDependencySpec { name, message, .. } => {
                assert_eq!(name, "broken");
                assert!(
                    message.contains("`version` must be a string"),
                    "expected version-type message; got `{message}`",
                );
            }
            other => panic!("expected InvalidDependencySpec, got {other:?}"),
        }
    }

    #[test]
    fn dependency_table_wrong_shape_rejected() {
        // Top-level `dependencies = "..."` must precede the `[package]`
        // header so TOML treats it as a top-level scalar (otherwise it would
        // land inside the `[package]` table per TOML's continuation rule).
        let src = r#"dependencies = "not-a-table"

[package]
name = "hello"
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => assert_eq!(key, "dependencies"),
            other => panic!("expected InvalidFieldType, got {other:?}"),
        }
    }

    #[test]
    fn dependency_unknown_key_soft_warns() {
        let src = r#"[package]
name = "hello"

[dependencies]
http = { version = "1.0", features = ["derive"] }
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.dependencies.get("http"),
            Some(&DependencySpec::Registry {
                version: req("1.0")
            }),
        );
        assert_eq!(m.warnings.len(), 1);
        assert!(
            m.warnings[0].message.contains("features"),
            "expected unknown-key warning to mention `features`; got `{}`",
            m.warnings[0].message,
        );
    }

    #[test]
    fn dependency_workspace_form_parses() {
        // `workspace = true` (design.md § Workspaces) is captured as a
        // dedicated variant — the workspace-resolver slice dereferences it
        // against `[workspace.dependencies]` at the workspace root before
        // the resolver runs. Slice 1 only captures the intent.
        let src = r#"[package]
name = "hello"

[dependencies]
http = { workspace = true }
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.dependencies.get("http"), Some(&DependencySpec::Workspace));
        assert!(m.warnings.is_empty(), "got warnings: {:?}", m.warnings);
    }

    #[test]
    fn workspace_root_detection_via_workspace_table() {
        // A `[workspace.dependencies]` table marks the manifest as a workspace
        // root and populates the shared-deps map. `dep_graph`'s upward
        // discovery (resolver follow-up (g)) keys on the root flag.
        let with_deps = r#"[package]
name = "ws"

[workspace]
members = ["core"]

[workspace.dependencies]
http = "1.2"
"#;
        let m = parse_manifest(&p(), with_deps).unwrap();
        assert!(
            m.is_workspace_root,
            "a [workspace] table marks a workspace root",
        );
        assert!(
            m.workspace_dependencies.contains_key("http"),
            "workspace.dependencies populated",
        );

        // A `[workspace]` carrying only `members` (no shared deps) is still a
        // root — the flag must not depend on the dependencies sub-table.
        let members_only = r#"[package]
name = "ws"

[workspace]
members = ["core", "cli"]
"#;
        let m = parse_manifest(&p(), members_only).unwrap();
        assert!(
            m.is_workspace_root,
            "a bare [workspace] with only members is still a workspace root",
        );
        assert!(m.workspace_dependencies.is_empty());

        // An ordinary package (no [workspace] table) is not a workspace root.
        let plain = r#"[package]
name = "core"

[dependencies]
http = { workspace = true }
"#;
        let m = parse_manifest(&p(), plain).unwrap();
        assert!(
            !m.is_workspace_root,
            "a package with no [workspace] table is not a workspace root",
        );
    }

    #[test]
    fn dependency_workspace_false_rejected() {
        let src = r#"[package]
name = "hello"

[dependencies]
http = { workspace = false }
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidDependencySpec { name, message, .. } => {
                assert_eq!(name, "http");
                assert!(
                    message.contains("must be the literal value `true`"),
                    "expected workspace-true-only message; got `{message}`",
                );
            }
            other => panic!("expected InvalidDependencySpec, got {other:?}"),
        }
    }

    #[test]
    fn dependency_workspace_with_version_rejected() {
        let src = r#"[package]
name = "hello"

[dependencies]
http = { workspace = true, version = "1.0" }
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidDependencySpec { name, message, .. } => {
                assert_eq!(name, "http");
                assert!(
                    message.contains("cannot be combined"),
                    "expected combination-rejection message; got `{message}`",
                );
            }
            other => panic!("expected InvalidDependencySpec, got {other:?}"),
        }
    }

    // ── PubGrub resolver slice 2: semver-constraint vocabulary ────

    #[test]
    fn semver_caret_constraint_parses() {
        let src = r#"[package]
name = "hello"

[dependencies]
http = "^1.2.0"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        // Caret matches `^1.2.0` — same as the bare-string `"1.2"` shorthand.
        assert_eq!(
            m.dependencies.get("http"),
            Some(&DependencySpec::Registry {
                version: req("^1.2.0")
            }),
        );
    }

    #[test]
    fn semver_exact_constraint_parses() {
        let src = r#"[package]
name = "hello"

[dependencies]
http = "=1.2.3"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.dependencies.get("http"),
            Some(&DependencySpec::Registry {
                version: req("=1.2.3")
            }),
        );
    }

    #[test]
    fn semver_range_constraint_parses() {
        let src = r#"[package]
name = "hello"

[dependencies]
http = ">=1.0, <1.5"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.dependencies.get("http"),
            Some(&DependencySpec::Registry {
                version: req(">=1.0, <1.5")
            }),
        );
    }

    #[test]
    fn semver_tilde_constraint_parses() {
        let src = r#"[package]
name = "hello"

[dependencies]
http = "~1.2"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.dependencies.get("http"),
            Some(&DependencySpec::Registry {
                version: req("~1.2")
            }),
        );
    }

    #[test]
    fn semver_wildcard_constraint_parses() {
        let src = r#"[package]
name = "hello"

[dependencies]
http = "*"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.dependencies.get("http"),
            Some(&DependencySpec::Registry { version: req("*") }),
        );
    }

    #[test]
    fn semver_bare_one_segment_parses() {
        // Bare `"1"` is `^1` — `>=1.0.0, <2.0.0`. Useful regression pin so
        // the resolver doesn't insist on three segments.
        let src = r#"[package]
name = "hello"

[dependencies]
http = "1"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.dependencies.get("http"),
            Some(&DependencySpec::Registry { version: req("1") }),
        );
    }

    #[test]
    fn semver_malformed_string_is_hard_error() {
        let src = r#"[package]
name = "hello"

[dependencies]
http = "not-a-version"
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidDependencySpec { name, message, .. } => {
                assert_eq!(name, "http");
                assert!(
                    message.contains("not a valid semver requirement"),
                    "expected semver parse failure; got `{message}`",
                );
            }
            other => panic!("expected InvalidDependencySpec, got {other:?}"),
        }
    }

    #[test]
    fn semver_malformed_inline_table_version_is_hard_error() {
        let src = r#"[package]
name = "hello"

[dependencies]
http = { version = ">>> bogus" }
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidDependencySpec { name, message, .. } => {
                assert_eq!(name, "http");
                assert!(
                    message.contains("not a valid semver requirement"),
                    "expected semver parse failure; got `{message}`",
                );
            }
            other => panic!("expected InvalidDependencySpec, got {other:?}"),
        }
    }

    #[test]
    fn semver_constraint_matches_compatible_version() {
        // Pin that the parsed VersionReq is the same object pubgrub will
        // intersect — a `0.8` constraint accepts `0.8.5` (caret default) and
        // rejects `0.7.0`. Compares using semver's own matches semantics.
        let src = r#"[package]
name = "hello"

[dependencies]
http = "0.8"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        let DependencySpec::Registry { version: vr } = m.dependencies.get("http").unwrap() else {
            panic!("expected Registry spec");
        };
        assert!(vr.matches(&semver::Version::parse("0.8.5").unwrap()));
        assert!(!vr.matches(&semver::Version::parse("0.7.0").unwrap()));
        assert!(!vr.matches(&semver::Version::parse("1.0.0").unwrap()));
    }

    #[test]
    fn warnings_remain_sorted_across_package_and_dependency_sources() {
        // Regression pin: warnings from `[package]` + `[dependencies]` should
        // merge into a single sorted list so diagnostic output is
        // deterministic regardless of insertion order.
        let src = r#"[package]
name = "hello"
zzhomepage = "https://example.com"

[dependencies]
http = { version = "1.0", aaunknown = "x" }
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.warnings.len(), 2);
        let messages: Vec<&str> = m.warnings.iter().map(|w| w.message.as_str()).collect();
        let mut sorted = messages.clone();
        sorted.sort();
        assert_eq!(messages, sorted);
    }

    #[test]
    fn kara_version_recognised_key_does_not_warn() {
        // Regression pin: `kara-version` was added to
        // KNOWN_PACKAGE_KEYS. If a future refactor drops it, the
        // unknown-key warning would silently fire and this test
        // catches that.
        let src = r#"[package]
name = "hello"
kara-version = "1.0"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert!(
            m.warnings.is_empty(),
            "kara-version should not produce unknown-key warning; got: {:?}",
            m.warnings
        );
    }

    // ── line 882: [target.X.dependencies] / [target.X.profile] ───

    #[test]
    fn target_dependencies_parse_into_per_triple_map() {
        let src = r#"[package]
name = "hello"

[target."x86_64-apple-darwin".dependencies]
http = "1.0"

[target."aarch64-unknown-linux-gnu".dependencies]
http = "2.0"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.dependencies.is_empty());
        assert!(m.warnings.is_empty());
        let mac = m.target_dependencies.get("x86_64-apple-darwin").unwrap();
        assert_eq!(
            mac.get("http"),
            Some(&DependencySpec::Registry {
                version: req("1.0")
            })
        );
        let lin = m
            .target_dependencies
            .get("aarch64-unknown-linux-gnu")
            .unwrap();
        assert_eq!(
            lin.get("http"),
            Some(&DependencySpec::Registry {
                version: req("2.0")
            })
        );
    }

    #[test]
    fn target_dev_dependencies_parse_into_per_triple_map() {
        let src = r#"[package]
name = "hello"

[target."x86_64-apple-darwin".dev-dependencies]
proptest = "0.4"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.dev_dependencies.is_empty());
        let mac = m
            .target_dev_dependencies
            .get("x86_64-apple-darwin")
            .unwrap();
        assert_eq!(
            mac.get("proptest"),
            Some(&DependencySpec::Registry {
                version: req("0.4")
            })
        );
    }

    #[test]
    fn target_profile_override_parses_to_compile_profile() {
        // `profile` is a string key inside the per-triple table — pin
        // both supported values (`embedded` and `kernel`) so a future
        // refactor that drops a profile from the parser surfaces here.
        let src = r#"[package]
name = "hello"
profile = "default"

[target."thumbv7em-none-eabi"]
profile = "embedded"

[target."x86_64-apple-darwin"]
profile = "kernel"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.profile, CompileProfile::Default);
        assert_eq!(
            m.target_profile_overrides.get("thumbv7em-none-eabi"),
            Some(&CompileProfile::Embedded)
        );
        assert_eq!(
            m.target_profile_overrides.get("x86_64-apple-darwin"),
            Some(&CompileProfile::Kernel)
        );
    }

    #[test]
    fn target_unknown_inner_key_soft_warns() {
        let src = r#"[package]
name = "hello"

[target."x86_64-apple-darwin"]
opt-level = 3
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.warnings.len(), 1);
        assert!(
            m.warnings[0].message.contains("target.x86_64-apple-darwin"),
            "warning should name the triple; got: {}",
            m.warnings[0].message
        );
        assert!(m.warnings[0].message.contains("opt-level"));
    }

    #[test]
    fn target_invalid_profile_value_is_hard_error() {
        let src = r#"[package]
name = "hello"

[target."x86_64-apple-darwin"]
profile = "high-speed"
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => {
                assert_eq!(key, "target.x86_64-apple-darwin.profile");
            }
            other => panic!("expected InvalidFieldType, got {other:?}"),
        }
    }

    #[test]
    fn target_invalid_dependency_shape_is_hard_error() {
        let src = r#"[package]
name = "hello"

[target."x86_64-apple-darwin".dependencies]
http = 42
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        assert!(matches!(err, ManifestError::InvalidDependencySpec { .. }));
    }

    #[test]
    fn target_section_must_be_table_when_not_a_triple() {
        // `[target]` value at the manifest root must be a table — a
        // scalar surfaces as the generic InvalidFieldType. Top-level
        // keys must come before any [table] section in TOML, so the
        // pre-table position is the only way to write this shape.
        let src = r#"target = 42

[package]
name = "hello"
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => assert_eq!(key, "target"),
            other => panic!("expected InvalidFieldType on `target`, got {other:?}"),
        }
    }

    #[test]
    fn build_default_target_captured_from_build_section() {
        let src = r#"[package]
name = "hello"

[build]
target = "x86_64-apple-darwin"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.build_default_target.as_deref(),
            Some("x86_64-apple-darwin")
        );
    }

    #[test]
    fn build_registry_proxy_captured_and_trimmed() {
        let src = r#"[package]
name = "hello"

[build]
registry-proxy = "  https://proxy.example/  "
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.build_registry_proxy.as_deref(),
            Some("https://proxy.example/")
        );
    }

    #[test]
    fn build_registry_proxy_absent_is_none() {
        let src = r#"[package]
name = "hello"

[build]
target = "native"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.build_registry_proxy, None);
    }

    #[test]
    fn build_registry_proxy_wrong_type_is_hard_error() {
        let src = r#"[package]
name = "hello"

[build]
registry-proxy = 42
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => {
                assert_eq!(key, "build.registry-proxy")
            }
            other => panic!("expected InvalidFieldType on `build.registry-proxy`, got {other:?}"),
        }
    }

    #[test]
    fn build_registry_proxy_empty_is_hard_error() {
        let src = r#"[package]
name = "hello"

[build]
registry-proxy = "   "
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        assert!(
            matches!(err, ManifestError::InvalidFieldType { key, .. } if key == "build.registry-proxy")
        );
    }

    #[test]
    fn build_registry_proxy_non_http_scheme_is_hard_error() {
        let src = r#"[package]
name = "hello"

[build]
registry-proxy = "ftp://proxy.example/"
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        assert!(
            matches!(err, ManifestError::InvalidFieldType { key, .. } if key == "build.registry-proxy")
        );
    }

    // --- [build].registry (direct-from-source, follow-ups (j)/(k)) --------

    #[test]
    fn build_registry_captured_and_trimmed() {
        let src = r#"[package]
name = "hello"

[build]
registry = "  https://registry.example/  "
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.build_registry.as_deref(),
            Some("https://registry.example/")
        );
    }

    #[test]
    fn build_registry_absent_is_none() {
        let src = r#"[package]
name = "hello"

[build]
target = "native"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.build_registry, None);
    }

    #[test]
    fn build_registry_wrong_type_is_hard_error() {
        let src = r#"[package]
name = "hello"

[build]
registry = 42
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => {
                assert_eq!(key, "build.registry")
            }
            other => panic!("expected InvalidFieldType on `build.registry`, got {other:?}"),
        }
    }

    #[test]
    fn build_registry_empty_is_hard_error() {
        let src = r#"[package]
name = "hello"

[build]
registry = "   "
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        assert!(
            matches!(err, ManifestError::InvalidFieldType { key, .. } if key == "build.registry")
        );
    }

    #[test]
    fn build_registry_non_http_scheme_is_hard_error() {
        let src = r#"[package]
name = "hello"

[build]
registry = "ftp://registry.example/"
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        assert!(
            matches!(err, ManifestError::InvalidFieldType { key, .. } if key == "build.registry")
        );
    }

    #[test]
    fn build_registry_and_proxy_coexist() {
        // A project can pin both: the proxy for normal builds and the direct
        // registry for `--no-proxy` builds. They are independent keys.
        let src = r#"[package]
name = "hello"

[build]
registry-proxy = "https://proxy.example/"
registry = "https://registry.example/"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(
            m.build_registry_proxy.as_deref(),
            Some("https://proxy.example/")
        );
        assert_eq!(
            m.build_registry.as_deref(),
            Some("https://registry.example/")
        );
    }

    #[test]
    fn build_default_target_absent_is_none() {
        let src = r#"[package]
name = "hello"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.build_default_target, None);
    }

    #[test]
    fn build_default_target_wrong_type_is_hard_error() {
        let src = r#"[package]
name = "hello"

[build]
target = 42
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => assert_eq!(key, "build.target"),
            other => panic!("expected InvalidFieldType on `build.target`, got {other:?}"),
        }
    }

    #[test]
    fn build_default_target_empty_string_is_hard_error() {
        let src = r#"[package]
name = "hello"

[build]
target = "   "
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => assert_eq!(key, "build.target"),
            other => panic!("expected InvalidFieldType on `build.target`, got {other:?}"),
        }
    }

    // ── `[build].targets` — multi-target check matrix (phase-10) ──

    #[test]
    fn build_targets_captured_in_declaration_order() {
        let src = r#"[package]
name = "hello"

[build]
targets = ["wasm_wasi", "native"]
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.build_targets, vec!["wasm_wasi", "native"]);
        assert!(m.warnings.is_empty());
    }

    #[test]
    fn build_targets_absent_is_empty() {
        let src = r#"[package]
name = "hello"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.build_targets.is_empty());
    }

    #[test]
    fn build_targets_unknown_name_is_hard_error() {
        // A soft warning would silently drop the target from a CI
        // verification matrix — the field's whole job is to prevent that.
        let src = r#"[package]
name = "hello"

[build]
targets = ["native", "wasm_wsi"]
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidBuildTargets { message, .. } => {
                assert!(message.contains("unknown target 'wasm_wsi'"), "{message}");
                assert!(message.contains("wasm_wasi"), "valid set listed: {message}");
            }
            other => panic!("expected InvalidBuildTargets, got {other:?}"),
        }
    }

    #[test]
    fn build_targets_later_track_is_refused() {
        for (name, track) in [("gpu", "the GPU track"), ("wasm_browser", "the web track")] {
            let src = format!(
                "[package]\nname = \"hello\"\n\n[build]\ntargets = [\"native\", \"{name}\"]\n"
            );
            let err = parse_manifest(&p(), &src).unwrap_err();
            match err {
                ManifestError::InvalidBuildTargets { message, .. } => {
                    assert!(
                        message.contains(&format!("target '{name}' is not in v1 ({track}"))
                            && message.ends_with("Valid targets: native, wasm_wasi"),
                        "{message}"
                    );
                }
                other => panic!("expected InvalidBuildTargets, got {other:?}"),
            }
        }
    }

    #[test]
    fn build_targets_duplicate_is_hard_error() {
        let src = r#"[package]
name = "hello"

[build]
targets = ["native", "native"]
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidBuildTargets { message, .. } => {
                assert!(message.contains("duplicate target 'native'"), "{message}");
            }
            other => panic!("expected InvalidBuildTargets, got {other:?}"),
        }
    }

    #[test]
    fn build_targets_non_array_is_hard_error() {
        let src = r#"[package]
name = "hello"

[build]
targets = "native"
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidBuildTargets { message, .. } => {
                assert!(message.contains("must be an array"), "{message}")
            }
            other => panic!("expected InvalidBuildTargets, got {other:?}"),
        }
    }

    /// An empty list names no target; leaving the key out means the host
    /// (B-2026-11-22-34).
    #[test]
    fn build_targets_empty_is_hard_error() {
        let src = "[package]\nname = \"hello\"\n\n[build]\ntargets = []\n";
        let err = parse_manifest(&p(), src).unwrap_err();
        assert!(
            err.to_string().contains("`[build].targets`: is empty"),
            "{err}"
        );
    }

    /// The package name, `-` read as `_`, is an import path's first
    /// segment, so it must be an identifier (B-2026-11-22-34).
    #[test]
    fn package_name_must_be_an_identifier() {
        for (name, suggest) in [("my app", "my_app"), ("fn", "fn_pkg"), ("1st", "p1st")] {
            let src = format!("[package]\nname = \"{name}\"\n");
            let err = parse_manifest(&p(), &src).unwrap_err().to_string();
            assert!(
                err.contains(&format!("did you mean `name = \"{suggest}\"`")),
                "{err}"
            );
        }
        assert!(parse_manifest(&p(), "[package]\nname = \"kara-data\"\n").is_ok());
    }

    #[test]
    fn authors_must_be_a_list_of_strings() {
        let src = "[package]\nname = \"hello\"\nauthors = \"Alice\"\n";
        let err = parse_manifest(&p(), src).unwrap_err().to_string();
        assert!(err.contains("a list of strings"), "{err}");
        assert!(parse_manifest(&p(), "[package]\nname = \"hello\"\nauthors = []\n").is_ok());
    }

    #[test]
    fn unknown_top_level_table_warns() {
        let src = "[package]\nname = \"hello\"\n\n[dependecies]\nx = \"1\"\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert!(
            m.warnings
                .iter()
                .any(|w| w.message.contains("unknown table `[dependecies]`")),
            "{:?}",
            m.warnings
        );
    }

    #[test]
    fn build_targets_non_string_entry_is_hard_error() {
        let src = r#"[package]
name = "hello"

[build]
targets = ["native", 42]
"#;
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidBuildTargets { message, .. } => {
                assert!(message.contains("entries must be strings"), "{message}");
            }
            other => panic!("expected InvalidBuildTargets, got {other:?}"),
        }
    }

    #[test]
    fn release_target_cpu_parses() {
        let src = r#"[package]
name = "hello"

[profile.release]
target-cpu = "apple-m4"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.release_target_cpu.as_deref(), Some("apple-m4"));
        assert!(m.warnings.is_empty());
    }

    #[test]
    fn release_target_cpu_absent_is_none() {
        let src = r#"[package]
name = "hello"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.release_target_cpu.is_none());
        // An empty [profile.release] table is also fine.
        let src = "[package]\nname = \"hello\"\n\n[profile.release]\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.release_target_cpu.is_none());
    }

    #[test]
    fn release_target_cpu_wrong_type_is_hard_error() {
        // A typo'd value must not silently drop the override — same
        // posture as `[build].targets`.
        for src in [
            "[package]\nname = \"hello\"\n\n[profile.release]\ntarget-cpu = 42\n",
            "[package]\nname = \"hello\"\n\n[profile.release]\ntarget-cpu = \"\"\n",
        ] {
            let err = parse_manifest(&p(), src).unwrap_err();
            match err {
                ManifestError::InvalidFieldType { key, .. } => {
                    assert_eq!(key, "profile.release.target-cpu")
                }
                other => panic!("expected InvalidFieldType on `release.target-cpu`, got {other:?}"),
            }
        }
    }

    #[test]
    fn release_cpu_baseline_parses() {
        for lvl in ["v1", "v2", "v3", "v4"] {
            let src = format!(
                "[package]\nname = \"hello\"\n\n[profile.release]\ncpu-baseline = \"{lvl}\"\n"
            );
            let m = parse_manifest(&p(), &src).unwrap();
            assert_eq!(m.release_cpu_baseline.as_deref(), Some(lvl));
            assert!(m.warnings.is_empty(), "level {lvl} warned unexpectedly");
        }
        // Absent → None.
        let m = parse_manifest(&p(), "[package]\nname = \"hello\"\n").unwrap();
        assert!(m.release_cpu_baseline.is_none());
    }

    #[test]
    fn release_cpu_baseline_invalid_is_hard_error() {
        // Outside the closed v1..v4 set (or wrong type) must hard-error, not
        // silently drop the baseline — same posture as `target-cpu`.
        for src in [
            "[package]\nname = \"hello\"\n\n[profile.release]\ncpu-baseline = \"v5\"\n",
            "[package]\nname = \"hello\"\n\n[profile.release]\ncpu-baseline = \"x86-64-v3\"\n",
            "[package]\nname = \"hello\"\n\n[profile.release]\ncpu-baseline = 3\n",
        ] {
            let err = parse_manifest(&p(), src).unwrap_err();
            match err {
                ManifestError::InvalidFieldType { key, .. } => {
                    assert_eq!(key, "profile.release.cpu-baseline")
                }
                other => {
                    panic!("expected InvalidFieldType on `release.cpu-baseline`, got {other:?}")
                }
            }
        }
    }

    #[test]
    fn cpu_baseline_native_override_maps_per_arch() {
        // design.md § Multiversioning > cpu-baseline table. x86-64 → target-CPU
        // name; aarch64 → architecture-version target-FEATURE (v1 is the
        // armv8-a/NEON floor, so no extra feature).
        assert_eq!(
            cpu_baseline_native_override("v1", "x86_64"),
            (Some("x86-64".to_string()), None)
        );
        assert_eq!(
            cpu_baseline_native_override("v3", "x86_64"),
            (Some("x86-64-v3".to_string()), None)
        );
        assert_eq!(
            cpu_baseline_native_override("v4", "x86_64"),
            (Some("x86-64-v4".to_string()), None)
        );
        assert_eq!(cpu_baseline_native_override("v1", "aarch64"), (None, None));
        assert_eq!(
            cpu_baseline_native_override("v2", "aarch64"),
            (None, Some("+v8.2a".to_string()))
        );
        assert_eq!(
            cpu_baseline_native_override("v3", "aarch64"),
            (None, Some("+v8.4a".to_string()))
        );
        assert_eq!(
            cpu_baseline_native_override("v4", "aarch64"),
            (None, Some("+v8.6a".to_string()))
        );
        // Unknown arch (e.g. wasm32) or unknown level → no override.
        assert_eq!(cpu_baseline_native_override("v3", "wasm32"), (None, None));
        assert_eq!(cpu_baseline_native_override("v9", "x86_64"), (None, None));
    }

    #[test]
    fn release_unknown_key_soft_warns() {
        let src = r#"[package]
name = "hello"

[profile.release]
target-cpu = "x86-64-v3"
lto = "fat"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.release_target_cpu.as_deref(), Some("x86-64-v3"));
        assert!(
            m.warnings
                .iter()
                .any(|w| w.message.contains("unknown key `[profile.release].lto`")),
            "expected a soft warning for the unknown key, got: {:?}",
            m.warnings,
        );
    }

    #[test]
    fn release_target_features_parses() {
        let src = r#"[package]
name = "hello"

[profile.release]
target-cpu = "apple-m4"
target-features = "+aes,-outline-atomics"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.release_target_cpu.as_deref(), Some("apple-m4"));
        assert_eq!(
            m.release_target_features.as_deref(),
            Some("+aes,-outline-atomics")
        );
        assert!(m.warnings.is_empty());
        // Absent key → None (independent of target-cpu's presence).
        let src = "[package]\nname = \"hello\"\n\n[profile.release]\ntarget-cpu = \"apple-m4\"\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.release_target_features.is_none());
    }

    #[test]
    fn release_target_features_wrong_type_is_hard_error() {
        for src in [
            "[package]\nname = \"hello\"\n\n[profile.release]\ntarget-features = 42\n",
            "[package]\nname = \"hello\"\n\n[profile.release]\ntarget-features = \"\"\n",
        ] {
            let err = parse_manifest(&p(), src).unwrap_err();
            match err {
                ManifestError::InvalidFieldType { key, .. } => {
                    assert_eq!(key, "profile.release.target-features")
                }
                other => {
                    panic!("expected InvalidFieldType on `release.target-features`, got {other:?}")
                }
            }
        }
    }

    // B-2026-11-05-12: `[profile.release]` is the spec's spelling; the bare
    // `[release]` that came first is still read, with a warning.
    #[test]
    fn legacy_release_table_is_read_with_a_warning() {
        let src = "[package]\nname = \"hello\"\n\n[release]\ntarget-cpu = \"apple-m4\"\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.release_target_cpu.as_deref(), Some("apple-m4"));
        assert!(
            m.warnings
                .iter()
                .any(|w| w.message.contains("is spelled `[profile.release]`")),
            "{:?}",
            m.warnings
        );
    }

    #[test]
    fn profile_release_wins_over_the_legacy_table_per_key() {
        let src = r#"[package]
name = "hello"

[release]
target-cpu = "old-cpu"
target-features = "+old"

[profile.release]
target-cpu = "new-cpu"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.release_target_cpu.as_deref(), Some("new-cpu"));
        assert_eq!(m.release_target_features.as_deref(), Some("+old"));
    }

    #[test]
    fn profile_release_sits_beside_profile_knobs() {
        let src = r#"[package]
name = "hello"

[profile]
panic = "abort"

[profile.release]
target-cpu = "apple-m4"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.release_target_cpu.as_deref(), Some("apple-m4"));
        assert!(m.warnings.is_empty(), "{:?}", m.warnings);
    }

    #[test]
    fn profile_dev_keys_soft_warn_by_name() {
        let src = "[package]\nname = \"hello\"\n\n[profile.dev]\nopt-level = 1\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert!(
            m.warnings
                .iter()
                .any(|w| w.message.contains("unknown key `[profile.dev].opt-level`")),
            "{:?}",
            m.warnings
        );
    }

    #[test]
    fn runtime_debug_metadata_reads_from_both_profiles() {
        let src = "[package]\nname = \"hello\"\n\n[profile.dev]\nruntime_debug_metadata = false\n\n[profile.release]\nruntime_debug_metadata = true\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.dev_runtime_debug_metadata, Some(false));
        assert_eq!(m.release_runtime_debug_metadata, Some(true));
        assert!(m.warnings.is_empty(), "{:?}", m.warnings);
        let m = parse_manifest(&p(), "[package]\nname = \"hello\"\n").unwrap();
        assert_eq!(m.dev_runtime_debug_metadata, None);
        assert_eq!(m.release_runtime_debug_metadata, None);
        let bad =
            "[package]\nname = \"hello\"\n\n[profile.dev]\nruntime_debug_metadata = \"yes\"\n";
        assert!(parse_manifest(&p(), bad).is_err());
    }
    #[test]
    fn toolchain_wasm_tools_parses() {
        let src = r#"[package]
name = "hello"

[toolchain]
wasm-tools = "1.251.0"
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.toolchain_wasm_tools.as_deref(), Some("1.251.0"));
        assert!(m.warnings.is_empty());
        // Absent table → None; empty [toolchain] table is also fine.
        let src = "[package]\nname = \"hello\"\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.toolchain_wasm_tools.is_none());
        let src = "[package]\nname = \"hello\"\n\n[toolchain]\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.toolchain_wasm_tools.is_none());
    }

    #[test]
    fn toolchain_wasm_tools_wrong_type_is_hard_error_and_unknown_key_soft_warns() {
        // A typo'd pin must not silently accept any version — same posture
        // as `[release].target-cpu`.
        for src in [
            "[package]\nname = \"hello\"\n\n[toolchain]\nwasm-tools = 1\n",
            "[package]\nname = \"hello\"\n\n[toolchain]\nwasm-tools = \"\"\n",
        ] {
            let err = parse_manifest(&p(), src).unwrap_err();
            match err {
                ManifestError::InvalidFieldType { key, .. } => {
                    assert_eq!(key, "toolchain.wasm-tools")
                }
                other => {
                    panic!("expected InvalidFieldType on `toolchain.wasm-tools`, got {other:?}")
                }
            }
        }
        let src = "[package]\nname = \"hello\"\n\n[toolchain]\nwit-bindgen = \"0.40.0\"\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.toolchain_wasm_tools.is_none());
        assert!(
            m.warnings
                .iter()
                .any(|w| w.message.contains("unknown key `[toolchain].wit-bindgen`")),
            "expected a soft warning for the unknown key, got: {:?}",
            m.warnings,
        );
    }

    #[test]
    fn wasm_table_parses() {
        let src = r#"[package]
name = "hello"

[wasm]
pool-size = 8
fallback = false
max-memory-pages = 4096
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.wasm_pool_size, Some(8));
        assert_eq!(m.wasm_fallback, Some(false));
        assert_eq!(m.wasm_max_memory_pages, Some(4096));
        assert!(m.warnings.is_empty());
        // Absent table → all None; empty [wasm] table is also fine.
        let src = "[package]\nname = \"hello\"\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.wasm_pool_size.is_none());
        assert!(m.wasm_fallback.is_none());
        assert!(m.wasm_max_memory_pages.is_none());
        let src = "[package]\nname = \"hello\"\n\n[wasm]\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.wasm_pool_size.is_none());
    }

    #[test]
    fn wasm_table_wrong_type_is_hard_error() {
        // A typo'd knob must not silently drop the override — same
        // posture as `[release].target-cpu`. Non-positive integers are
        // the integer-key typo shape (`pool-size = 0` can't mean
        // anything; `-1` is a sign error).
        for (src, key) in [
            (
                "[package]\nname = \"hello\"\n\n[wasm]\npool-size = \"8\"\n",
                "wasm.pool-size",
            ),
            (
                "[package]\nname = \"hello\"\n\n[wasm]\npool-size = 0\n",
                "wasm.pool-size",
            ),
            (
                "[package]\nname = \"hello\"\n\n[wasm]\nfallback = \"false\"\n",
                "wasm.fallback",
            ),
            (
                "[package]\nname = \"hello\"\n\n[wasm]\nmax-memory-pages = -1\n",
                "wasm.max-memory-pages",
            ),
        ] {
            let err = parse_manifest(&p(), src).unwrap_err();
            match err {
                ManifestError::InvalidFieldType { key: k, .. } => assert_eq!(k, key),
                other => panic!("expected InvalidFieldType on `{key}`, got {other:?}"),
            }
        }
    }

    #[test]
    fn wasm_table_unknown_key_soft_warns() {
        let src = "[package]\nname = \"hello\"\n\n[wasm]\nstack-size = 4\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert!(m.wasm_pool_size.is_none());
        assert!(
            m.warnings
                .iter()
                .any(|w| w.message.contains("unknown key `[wasm].stack-size`")),
            "expected a soft warning for the unknown key, got: {:?}",
            m.warnings,
        );
    }

    // ===== `[profile]`-table substrate (phase-8 prerequisite entry) =====

    fn eff(verb: EffectVerbKind, resource: &str) -> Effect {
        Effect {
            verb,
            resource: resource.to_string(),
        }
    }

    #[test]
    fn compile_profile_forbids_matches_doc_table() {
        // slice 2 — the queryable form of the doc-comment forbidden table.
        let heap = eff(EffectVerbKind::Allocates, "Heap");
        let arena = eff(EffectVerbKind::Allocates, "Arena");
        let panics = eff(EffectVerbKind::Panics, "");
        let blocks = eff(EffectVerbKind::Blocks, "");
        let reads = eff(EffectVerbKind::Reads, "Clock");

        // `default` forbids nothing.
        for e in [&heap, &arena, &panics, &blocks, &reads] {
            assert!(!CompileProfile::Default.forbids_effect(e), "{e:?}");
        }
        // `embedded` forbids `allocates(Heap)` specifically — not other
        // allocation resources, not panics/blocks.
        assert!(CompileProfile::Embedded.forbids_effect(&heap));
        assert!(!CompileProfile::Embedded.forbids_effect(&arena));
        assert!(!CompileProfile::Embedded.forbids_effect(&panics));
        assert!(!CompileProfile::Embedded.forbids_effect(&blocks));
        // `kernel` forbids `allocates` of ANY resource, plus panics/blocks/
        // suspends.
        assert!(CompileProfile::Kernel.forbids_effect(&heap));
        assert!(CompileProfile::Kernel.forbids_effect(&arena));
        assert!(CompileProfile::Kernel.forbids_effect(&panics));
        assert!(CompileProfile::Kernel.forbids_effect(&blocks));
        assert!(CompileProfile::Kernel.forbids_effect(&eff(EffectVerbKind::Suspends, "")));
        assert!(!CompileProfile::Kernel.forbids_effect(&reads));
    }

    #[test]
    fn compile_profile_forbidden_effects_list() {
        // slice 2 — the canonical representative list for introspection.
        assert!(CompileProfile::Default.forbidden_effects().is_empty());
        assert_eq!(
            CompileProfile::Embedded.forbidden_effects(),
            vec![eff(EffectVerbKind::Allocates, "Heap")]
        );
        let kernel = CompileProfile::Kernel.forbidden_effects();
        assert_eq!(kernel.len(), 4);
        assert!(kernel.contains(&eff(EffectVerbKind::Allocates, "Heap")));
        assert!(kernel.contains(&eff(EffectVerbKind::Panics, "")));
        assert!(kernel.contains(&eff(EffectVerbKind::Blocks, "")));
        assert!(kernel.contains(&eff(EffectVerbKind::Suspends, "")));
        // Every representative entry round-trips through `forbids_effect`.
        for e in &kernel {
            assert!(CompileProfile::Kernel.forbids_effect(e), "{e:?}");
        }
    }

    #[test]
    fn profile_table_absent_or_empty_yields_knobless_config() {
        // slice 1 — the carrier mirrors the scalar profile with no knobs.
        let m = parse_manifest(&p(), "[package]\nname = \"hello\"\n").unwrap();
        assert_eq!(m.profile_config, ProfileConfig::with_profile(m.profile));
        assert!(m.profile_config.guarded_knobs.is_empty());
        let src = "[package]\nname = \"hello\"\nprofile = \"embedded\"\n\n[profile]\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.profile_config.profile, CompileProfile::Embedded);
        assert!(m.profile_config.guarded_knobs.is_empty());
    }

    #[test]
    fn profile_table_unknown_key_soft_warns() {
        // An unrecognised `[profile]` key soft-warns (drop-on-the-floor
        // discipline, same as `[wasm]`). `overflow_checks` is a reserved-but-
        // unimplemented future knob, so it stands in for "unknown" here.
        let src = "[package]\nname = \"hello\"\n\n[profile]\noverflow_checks = true\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert!(
            m.warnings.iter().any(|w| w
                .message
                .contains("unknown key `[profile].overflow_checks`")),
            "expected a soft warning, got: {:?}",
            m.warnings,
        );
    }

    #[test]
    fn profile_table_non_table_is_hard_error() {
        // slice 1 — a root-level `profile` that is not a table (the knob-table
        // slot is `[profile]`) hard-errors, so a misplaced value can't be
        // silently read as an empty knob table. Profile *selection* lives at
        // `[package].profile`, which is unaffected (absent → default).
        let src = "profile = 1\n\n[package]\nname = \"hello\"\n";
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => assert_eq!(key, "profile"),
            other => panic!("expected InvalidFieldType on `profile`, got {other:?}"),
        }
    }

    #[test]
    fn moot_knob_scaffold_flags_heap_forbidding_profiles() {
        // slice 4 — the reusable moot-flag scaffold. A knob guarding
        // `allocates(Heap)` is moot on a profile that forbids the heap
        // outright. Exercised with a synthetic knob (no production knob
        // registers one yet); downstream knobs reuse this exact logic.
        let knob = ProfileKnob {
            name: "panic_on_alloc_failure".to_string(),
            guarded_verb: EffectVerbKind::Allocates,
            guarded_resource: "Heap".to_string(),
        };
        // Moot on embedded + kernel (both forbid the heap).
        for profile in [CompileProfile::Embedded, CompileProfile::Kernel] {
            let cfg = ProfileConfig {
                profile,
                guarded_knobs: vec![knob.clone()],
                ..Default::default()
            };
            let errs = cfg.moot_knob_errors();
            assert_eq!(errs.len(), 1, "{profile:?}");
            assert!(errs[0].contains("panic_on_alloc_failure"), "{}", errs[0]);
            assert!(errs[0].contains("allocates(Heap)"), "{}", errs[0]);
            assert!(errs[0].contains(profile.as_str()), "{}", errs[0]);
        }
        // Not moot on default (heap permitted) — the knob has real effect.
        let cfg = ProfileConfig {
            profile: CompileProfile::Default,
            guarded_knobs: vec![knob],
            ..Default::default()
        };
        assert!(cfg.moot_knob_errors().is_empty());
        // An empty knob set never produces a moot finding (the substrate
        // state today on every profile).
        for profile in [
            CompileProfile::Default,
            CompileProfile::Embedded,
            CompileProfile::Kernel,
        ] {
            assert!(ProfileConfig::with_profile(profile)
                .moot_knob_errors()
                .is_empty());
        }
    }

    // ===== `panic_on_alloc_failure` knob (phase-8-stdlib-floor item 3) =====

    #[test]
    fn panic_on_alloc_failure_false_parsed_on_default() {
        let src = "[package]\nname = \"hello\"\n\n[profile]\npanic_on_alloc_failure = false\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.profile_config.panic_on_alloc_failure, Some(false));
        assert!(!m.profile_config.panics_on_alloc_failure());
        // Present key registers the heap-guarding knob (not moot on default).
        assert_eq!(m.profile_config.guarded_knobs.len(), 1);
        assert_eq!(
            m.profile_config.guarded_knobs[0].name,
            "panic_on_alloc_failure"
        );
    }

    #[test]
    fn panic_on_alloc_failure_true_parsed_on_default() {
        let src = "[package]\nname = \"hello\"\n\n[profile]\npanic_on_alloc_failure = true\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.profile_config.panic_on_alloc_failure, Some(true));
        assert!(m.profile_config.panics_on_alloc_failure());
    }

    #[test]
    fn panic_on_alloc_failure_absent_defaults_true() {
        let m = parse_manifest(&p(), "[package]\nname = \"hello\"\n").unwrap();
        assert_eq!(m.profile_config.panic_on_alloc_failure, None);
        assert!(m.profile_config.panics_on_alloc_failure());
    }

    #[test]
    fn panic_on_alloc_failure_moot_on_heap_forbidding_profiles() {
        for prof in ["embedded", "kernel"] {
            let src = format!(
                "[package]\nname = \"hello\"\nprofile = \"{prof}\"\n\n[profile]\npanic_on_alloc_failure = false\n"
            );
            let err = parse_manifest(&p(), &src).unwrap_err();
            match err {
                ManifestError::ProfileKnobMoot { message, .. } => {
                    assert!(message.contains("panic_on_alloc_failure"), "{message}");
                    assert!(message.contains("allocates(Heap)"), "{message}");
                    assert!(message.contains(prof), "{message}");
                }
                other => panic!("expected ProfileKnobMoot on {prof}, got {other:?}"),
            }
        }
    }

    #[test]
    fn panic_on_alloc_failure_non_bool_hard_errors() {
        let src = "[package]\nname = \"hello\"\n\n[profile]\npanic_on_alloc_failure = \"yes\"\n";
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => {
                assert_eq!(key, "profile.panic_on_alloc_failure");
            }
            other => panic!("expected InvalidFieldType, got {other:?}"),
        }
    }

    // ===== `panic = "unwind" | "abort"` knob (phase-8-stdlib-floor slice 1) =====

    #[test]
    fn panic_strategy_abort_parsed() {
        let src = "[package]\nname = \"hello\"\n\n[profile]\npanic = \"abort\"\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.profile_config.panic, Some(PanicStrategy::Abort));
        assert_eq!(m.profile_config.panic_strategy(), PanicStrategy::Abort);
        // Not a runtime-effect knob → registers no `ProfileKnob`.
        assert!(m.profile_config.guarded_knobs.is_empty());
    }

    #[test]
    fn panic_strategy_unwind_parsed() {
        let src = "[package]\nname = \"hello\"\n\n[profile]\npanic = \"unwind\"\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.profile_config.panic, Some(PanicStrategy::Unwind));
        assert_eq!(m.profile_config.panic_strategy(), PanicStrategy::Unwind);
    }

    #[test]
    fn panic_strategy_unset_defaults_to_abort_on_every_profile() {
        // v1 is abort-only: every profile defaults to abort when the key is
        // absent (the spec's `default` → unwind is the v1.x end-state, gated on
        // the slice-9 unwind codegen).
        for prof in ["default", "embedded", "kernel"] {
            let src = format!("[package]\nname = \"hello\"\nprofile = \"{prof}\"\n");
            let m = parse_manifest(&p(), &src).unwrap();
            assert_eq!(m.profile_config.panic, None, "{prof}");
            assert_eq!(
                m.profile_config.panic_strategy(),
                PanicStrategy::Abort,
                "{prof}"
            );
        }
    }

    #[test]
    fn panic_strategy_explicit_overrides_profile_default() {
        // An explicit `panic = "unwind"` beats the profile default (abort at v1).
        let src = "[package]\nname = \"hello\"\n\n[profile]\npanic = \"unwind\"\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.profile_config.panic_strategy(), PanicStrategy::Unwind);
    }

    #[test]
    fn panic_strategy_unknown_value_names_valid_set() {
        let src = "[package]\nname = \"hello\"\n\n[profile]\npanic = \"fast\"\n";
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, expected, .. } => {
                assert_eq!(key, "profile.panic");
                assert!(
                    expected.contains("unwind") && expected.contains("abort"),
                    "{expected}"
                );
            }
            other => panic!("expected InvalidFieldType, got {other:?}"),
        }
    }

    #[test]
    fn panic_strategy_non_string_hard_errors() {
        let src = "[package]\nname = \"hello\"\n\n[profile]\npanic = true\n";
        let err = parse_manifest(&p(), src).unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => {
                assert_eq!(key, "profile.panic");
            }
            other => panic!("expected InvalidFieldType, got {other:?}"),
        }
    }

    #[test]
    fn merge_target_overlay_extends_dependencies() {
        let mut m = parse_manifest(
            &p(),
            r#"[package]
name = "hello"

[dependencies]
core = "1.0"

[target."x86_64-apple-darwin".dependencies]
mac-only = "0.1"
"#,
        )
        .unwrap();
        // Without overlay, dependencies has core but not mac-only.
        assert_eq!(m.dependencies.len(), 1);
        assert!(m.dependencies.contains_key("core"));

        // Active = Linux: no overlay activates.
        let linux = merge_target_overlay(&m, Some("x86_64-unknown-linux-gnu"));
        assert_eq!(linux.dependencies.len(), 1);
        assert!(!linux.dependencies.contains_key("mac-only"));

        // Active = mac: overlay merges.
        let mac = merge_target_overlay(&m, Some("x86_64-apple-darwin"));
        assert_eq!(mac.dependencies.len(), 2);
        assert!(mac.dependencies.contains_key("mac-only"));
        assert!(mac.dependencies.contains_key("core"));

        // None active triple is a no-op.
        let none = merge_target_overlay(&m, None);
        assert_eq!(none.dependencies.len(), 1);

        // Confirm the base manifest is untouched (merge returns a copy).
        m.dependencies.insert("touched".into(), registry_dep("0.1"));
        let after = merge_target_overlay(&m, Some("x86_64-apple-darwin"));
        assert!(after.dependencies.contains_key("touched"));
    }

    #[test]
    fn merge_target_overlay_overrides_profile() {
        let m = parse_manifest(
            &p(),
            r#"[package]
name = "hello"
profile = "default"

[target."thumbv7em-none-eabi"]
profile = "embedded"
"#,
        )
        .unwrap();
        assert_eq!(m.profile, CompileProfile::Default);
        let active = merge_target_overlay(&m, Some("thumbv7em-none-eabi"));
        assert_eq!(active.profile, CompileProfile::Embedded);
        // Non-matching triple leaves the default profile intact.
        let other = merge_target_overlay(&m, Some("x86_64-apple-darwin"));
        assert_eq!(other.profile, CompileProfile::Default);
    }

    #[test]
    fn merge_target_overlay_overlay_dep_replaces_base() {
        // Same name in base + overlay → overlay entry wins (most-specific).
        let m = parse_manifest(
            &p(),
            r#"[package]
name = "hello"

[dependencies]
http = "1.0"

[target."x86_64-apple-darwin".dependencies]
http = "2.0"
"#,
        )
        .unwrap();
        let mac = merge_target_overlay(&m, Some("x86_64-apple-darwin"));
        let DependencySpec::Registry { version: vr } = mac.dependencies.get("http").unwrap() else {
            panic!("expected Registry");
        };
        // ^2.0 matches 2.x but not 1.x — pins the overlay won.
        assert!(vr.matches(&semver::Version::parse("2.1.0").unwrap()));
        assert!(!vr.matches(&semver::Version::parse("1.9.0").unwrap()));
    }

    fn registry_dep(s: &str) -> DependencySpec {
        DependencySpec::Registry { version: req(s) }
    }

    #[test]
    fn link_table_parses_libs_and_search_paths() {
        // The motivating self-hosting case: link `libLLVM-18` from a pinned
        // libdir (`docs/spikes/self-hosting-llvm-c-ffi.md` § Linking).
        let src = r#"[package]
name = "selfhost-codegen"

[link]
libs = ["LLVM-18"]
search-paths = ["/opt/homebrew/opt/llvm@18/lib"]
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.link_libs, vec!["LLVM-18".to_string()]);
        assert_eq!(
            m.link_search_paths,
            vec!["/opt/homebrew/opt/llvm@18/lib".to_string()]
        );
        assert!(m.warnings.is_empty());
    }

    #[test]
    fn link_table_absent_is_empty() {
        let m = parse_manifest(&p(), "[package]\nname = \"hello\"\n").unwrap();
        assert!(m.link_libs.is_empty());
        assert!(m.link_search_paths.is_empty());
        // An empty `[link]` table is fine too — two empty vecs, no warning.
        let m = parse_manifest(&p(), "[package]\nname = \"hello\"\n\n[link]\n").unwrap();
        assert!(m.link_libs.is_empty());
        assert!(m.link_search_paths.is_empty());
        assert!(m.warnings.is_empty());
    }

    #[test]
    fn lib_table_parses_name_and_crate_type() {
        let src =
            "[package]\nname = \"pkg\"\n\n[lib]\nname = \"kernels\"\ncrate-type = \"cdylib\"\n";
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.lib_name.as_deref(), Some("kernels"));
        assert_eq!(m.lib_crate_type.as_deref(), Some("cdylib"));
        assert!(m.warnings.is_empty());
    }

    #[test]
    fn lib_table_absent_is_none() {
        let m = parse_manifest(&p(), "[package]\nname = \"pkg\"\n").unwrap();
        assert!(m.lib_name.is_none());
        assert!(m.lib_crate_type.is_none());
    }

    #[test]
    fn lib_table_rejects_unknown_crate_type() {
        let src = "[package]\nname = \"pkg\"\n\n[lib]\ncrate-type = \"rlib\"\n";
        assert!(
            parse_manifest(&p(), src).is_err(),
            "unknown crate-type must error"
        );
    }

    #[test]
    fn link_table_accepts_multiple_entries_in_order() {
        let src = r#"[package]
name = "hello"

[link]
libs = ["LLVM-18", "z"]
search-paths = ["/a", "/b"]
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.link_libs, vec!["LLVM-18".to_string(), "z".to_string()]);
        assert_eq!(
            m.link_search_paths,
            vec!["/a".to_string(), "/b".to_string()]
        );
    }

    #[test]
    fn link_table_trims_whitespace() {
        let src = r#"[package]
name = "hello"

[link]
libs = ["  LLVM-18  "]
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.link_libs, vec!["LLVM-18".to_string()]);
    }

    #[test]
    fn link_table_wrong_type_is_hard_error() {
        // A non-array `libs`, a non-string element, or an empty/whitespace
        // element must each hard-error — any of them would emit a malformed
        // or meaningless `-l`/`-L` flag onto the `cc` line.
        for (src, expected_key) in [
            (
                "[package]\nname = \"h\"\n\n[link]\nlibs = \"LLVM-18\"\n",
                "link.libs",
            ),
            (
                "[package]\nname = \"h\"\n\n[link]\nlibs = [42]\n",
                "link.libs",
            ),
            (
                "[package]\nname = \"h\"\n\n[link]\nlibs = [\"\"]\n",
                "link.libs",
            ),
            (
                "[package]\nname = \"h\"\n\n[link]\nlibs = [\"  \"]\n",
                "link.libs",
            ),
            (
                "[package]\nname = \"h\"\n\n[link]\nsearch-paths = \"/lib\"\n",
                "link.search-paths",
            ),
            (
                "[package]\nname = \"h\"\n\n[link]\nsearch-paths = [0]\n",
                "link.search-paths",
            ),
        ] {
            let err = parse_manifest(&p(), src).unwrap_err();
            match err {
                ManifestError::InvalidFieldType { key, .. } => assert_eq!(key, expected_key),
                other => panic!("expected InvalidFieldType on `{expected_key}`, got {other:?}"),
            }
        }
    }

    #[test]
    fn link_non_table_is_hard_error() {
        // A top-level `link = 42` (a bare key before the first table header,
        // so it's not swallowed into `[package]`) makes the `[link]` lookup
        // resolve to a non-table value → hard error.
        let err = parse_manifest(&p(), "link = 42\n\n[package]\nname = \"h\"\n").unwrap_err();
        match err {
            ManifestError::InvalidFieldType { key, .. } => assert_eq!(key, "link"),
            other => panic!("expected InvalidFieldType on `link`, got {other:?}"),
        }
    }

    #[test]
    fn link_unknown_key_soft_warns() {
        let src = r#"[package]
name = "hello"

[link]
libs = ["LLVM-18"]
frameworks = ["CoreFoundation"]
"#;
        let m = parse_manifest(&p(), src).unwrap();
        assert_eq!(m.link_libs, vec!["LLVM-18".to_string()]);
        assert!(
            m.warnings
                .iter()
                .any(|w| w.message.contains("unknown key `[link].frameworks`")),
            "expected a soft warning for the unknown `[link]` key, got: {:?}",
            m.warnings,
        );
    }
}
