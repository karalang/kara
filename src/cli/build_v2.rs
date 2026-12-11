//! `karac build` on v2 (M3 item 4, CLI half, B-2026-10-22-14): the program is
//! checked as `karac check` checks it, built to MIR and compiled by mir-llvm
//! into a native executable. A package with several modules is built as one
//! source (project mode, src/cli/project_v2.rs), from a member file or, with
//! no file named, from the package in the current directory. A flag v2 does not
//! honour yet, or one whose feature went to the archive with the legacy
//! pipeline at M3, is refused by name.

use super::*;

/// The build flags, as `karac build` parsed them.
pub(super) struct BuildArgs<'a> {
    pub output: OutputMode,
    pub offline: bool,
    pub no_proxy: bool,
    pub concurrency_report: bool,
    pub simd_report: bool,
    pub enable_hot_swap: bool,
    pub target: Option<&'a str>,
    pub bindings: Option<BindingsMode>,
    #[cfg_attr(not(feature = "llvm"), allow(dead_code))]
    pub target_cpu: Option<&'a str>,
    #[cfg_attr(not(feature = "llvm"), allow(dead_code))]
    pub target_features: Option<&'a str>,
    pub wasm_threads: bool,
    pub monomorphization_budget: crate::monomorphization::MonomorphizationBudget,
    pub release: bool,
    pub crate_type: NativeCrateType,
    pub out_path: Option<&'a str>,
    pub lint_overrides: crate::lints::CliLintOverrides,
}

/// `karac build <file>` on v2.
pub(super) fn cmd_build_v2_file(filename: &str, a: BuildArgs) {
    refuse_unsupported(&a);
    refuse_triple(a.target, a.output);
    set_cross_triple(a.target);
    let output = a.output;
    let manifest = run_manifest_preamble(filename, output, None, false);
    refuse_hot_swap(&a, manifest.as_ref().map(|m| m.profile));
    // Every pass checks for the build's target, so it is set whether or
    // not this binary has a backend (B-2026-10-31-36).
    #[cfg_attr(not(feature = "llvm"), allow(unused_variables))]
    let wasm = set_wasm_target(&a);
    #[cfg(feature = "llvm")]
    if wasm {
        apply_wasm_cpu(&a);
    } else {
        apply_cpu(&a, |pick| {
            manifest_release_field_for(filename, output, pick)
        });
    }
    // The `[link]` table's libraries, for the program's `extern "C"`
    // functions (B-2026-10-22-10).
    super::args::install_manifest_link(filename);
    let project = super::run_v2::package_source(filename, false, output, "build");
    let stem = std::path::Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("main");
    let exe = a
        .out_path
        .map_or_else(|| format!("{stem}{}", exe_suffix(&a)), str::to_string);
    build(filename, project, manifest.as_ref(), a, &exe, None);
}

/// `karac build` with no file on v2: the package in the current directory,
/// from its `src/main.kara`, into `<root>/dist/<package name>` (or `-o`).
pub(super) fn cmd_build_v2_project(a: BuildArgs) {
    refuse_unsupported(&a);
    // `[build] targets` names what a plain build builds (review-thread ruling
    // 2026-11-16): each of them, in order, as `--target=<name>` builds it.
    if a.target.is_none() {
        if let Some(targets) = declared_build_targets() {
            build_each_target(&targets);
        }
    }
    // Every pass, the package check included, checks for the build's
    // target, so it is set whether or not this binary has a backend
    // (B-2026-10-31-36).
    #[cfg_attr(not(feature = "llvm"), allow(unused_variables))]
    let wasm = set_wasm_target(&a);
    // The CPU listing needs no package.
    #[cfg(feature = "llvm")]
    list_cpus_if_asked(&a);
    let output = a.output;
    let cwd = std::env::current_dir().unwrap_or_else(|e| {
        fail_with(
            &format!("error: cannot read current directory: {e}"),
            output,
        );
        process::exit(1);
    });
    let (root, raw) = manifest::load_from_cwd(&cwd).unwrap_or_else(|e| {
        emit_manifest_error(&e, output);
        process::exit(1);
    });
    if raw.is_virtual {
        super::build_cmds::run_in_members(&root, &raw, output);
    }
    if !super::build_cmds::enforce_toolchain_pin(&root, output) {
        process::exit(1);
    }
    // The target: `--target`, else `[build].target`, else the host. A
    // triple selects the `[target.<triple>.*]` overlay and, when it is not
    // the host's, is what the build emits and links for (B-2026-10-27-4).
    let target = a.target.or(raw.build_default_target.as_deref());
    refuse_triple(target, output);
    let overlay = match target {
        _ if is_wasm_wasi(&a) => "wasm32-wasip1".to_string(),
        Some(t) if !crate::target::is_v1_target_name(t) => t.to_string(),
        _ => crate::build_cache::host_target_triple(),
    };
    set_cross_triple(Some(overlay.as_str()));
    let mf = manifest::merge_target_overlay(&raw, Some(overlay.as_str()));
    refuse_hot_swap(&a, Some(mf.profile));
    super::build_cmds::emit_manifest_warnings(&mf, output);
    #[cfg(feature = "llvm")]
    if wasm {
        apply_wasm_cpu(&a);
    } else {
        apply_cpu(&a, |pick| pick(&mf));
    }
    if !mf.link_libs.is_empty() || !mf.link_search_paths.is_empty() {
        crate::target::set_native_link_config(mf.link_libs.clone(), mf.link_search_paths.clone());
    }
    // The dependencies, fetched and pinned in kara.lock as the legacy build
    // does: `--offline` reads them from `vendor/`, `--no-proxy` fetches a
    // registry dependency from its registry directly.
    if !a.offline {
        emit_no_proxy_note(a.no_proxy);
    }
    let has_deps =
        !mf.dependencies.is_empty() || !mf.dev_dependencies.is_empty() || mf.kara_version.is_some();
    let vendor = root.join("vendor");
    if a.offline && has_deps && !vendor.is_dir() {
        emit_offline_no_vendor_dir(&vendor, output);
        process::exit(1);
    }
    let resolution = if has_deps {
        let offline_root = a.offline.then_some(vendor.as_path());
        run_dep_resolution(
            &root,
            mf.clone(),
            output,
            offline_root,
            false,
            a.no_proxy,
            true,
        )
        .unwrap_or_else(|()| process::exit(1))
    } else {
        None
    };
    // The walk follows the build target: a wasm build takes the `_wasm`
    // platform modules.
    let walk = WalkerOpts {
        target: walk_platform_for_target(target.unwrap_or("native")),
        ..WalkerOpts::default()
    };
    let walked = walker::walk_project(&root, walk).unwrap_or_else(|e| {
        emit_walker_error(&e, output);
        process::exit(1);
    });
    let deps = dep_package_walks(&root, resolution.as_ref(), walk.target, output)
        .unwrap_or_else(|()| process::exit(1));
    // The package-wide check walks these too, the fetched ones included.
    install_resolved_dep_walks(deps.clone());
    let tree =
        module::build_program_tree_with_deps(&walked, &deps, module::BuildTreeOpts::default())
            .unwrap_or_else(|e| {
                emit_build_tree_error(&e, output);
                process::exit(1);
            });
    // A missing `src/`, an empty one, or one with no entry file was refused
    // by the walk and the tree. A library package (`src/lib.kara`, as
    // `karac new --lib` makes it) has no `main`, and 0.8 has no library
    // artifact (`--crate-type` is the exported C ABI, deferred.md), so its
    // build is its check: the packages that depend on it compile it into
    // themselves (B-2026-10-31-22).
    let entry = walked
        .entry_file()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| root.join("src").join("main.kara"));
    if walked.entry != walker::EntryKind::Bin {
        super::run_check_cmds::cmd_check_project(
            output,
            false,
            false,
            a.lint_overrides.clone(),
            a.target,
            None,
            None,
        );
        if output == OutputMode::Text {
            println!(
                "library package `{}`: checked, nothing to link (a library has no `main`; \
                 the packages that depend on it build it)",
                mf.name
            );
        }
        return;
    }
    let summary = ProjectSummary {
        name: &mf.name,
        edition: &mf.edition,
        root: &root,
        walked: &walked,
        platform: walk.target,
        deps: &deps,
    };
    let filename = super::project_v2::shown(&entry);
    // One module is a lone file; anything else (a parse error included,
    // which the package check reports) is the package.
    let project = (!tree.parse_errors.is_empty()
        || tree.tree.modules.iter().filter(|m| !m.is_synthetic).count() > 1)
        .then(|| super::run_v2::combine(&root, &tree.tree, output, "build"));
    if project.is_none() {
        super::run_v2::refuse_lone_package_imports(&root, output);
    }
    // The package's own output goes in `dist/`, which the scaffold's
    // `.gitignore` ignores and `karac clean` removes (design.md § Build
    // cache), under the target's directory: `dist/native/<pkg>`,
    // `dist/wasm/<pkg>.wasm` (design.md § Target build artifacts,
    // B-2026-11-05-12). A workspace member's goes in the workspace root's
    // `dist/`, which every member shares (B-2026-11-13-60).
    let exe = a.out_path.map_or_else(
        || {
            let dist = super::build_cmds::output_root(&root)
                .join("dist")
                .join(if is_wasm_wasi(&a) { "wasm" } else { "native" });
            if let Err(e) = std::fs::create_dir_all(&dist) {
                fail_with(
                    &format!("error: cannot create {}: {e}", dist.display()),
                    output,
                );
                process::exit(1);
            }
            let name = format!("{}{}", mf.name, exe_suffix(&a));
            dist.join(name).display().to_string()
        },
        str::to_string,
    );
    let fields = (output == OutputMode::Json).then(|| summary.json_fields());
    build(&filename, project, Some(&mf), a, &exe, fields.as_deref());
}

/// The package's `[build] targets` when a plain build must build them one by
/// one: declared, not `native` alone, and with no `[build].target` choosing.
fn declared_build_targets() -> Option<Vec<String>> {
    let cwd = std::env::current_dir().ok()?;
    let (_, mf) = manifest::load_from_cwd(&cwd).ok()?;
    let one_native = mf.build_targets.len() == 1 && mf.build_targets[0] == "native";
    (!mf.is_virtual
        && !mf.build_targets.is_empty()
        && !one_native
        && mf.build_default_target.is_none())
    .then_some(mf.build_targets)
}

/// Run this `karac build` once per target, adding `--target=<name>`; the
/// first failure ends the command with its exit code.
fn build_each_target(targets: &[String]) -> ! {
    let exe = std::env::current_exe().unwrap_or_else(|e| {
        eprintln!("error: cannot find the karac executable to build each target: {e}");
        process::exit(1);
    });
    for t in targets {
        let status = process::Command::new(&exe)
            .args(std::env::args_os().skip(1))
            .arg(format!("--target={t}"))
            .status();
        match status {
            Ok(s) if s.success() => {}
            Ok(s) => process::exit(s.code().unwrap_or(1)),
            Err(e) => {
                eprintln!("error: cannot run karac for target `{t}`: {e}");
                process::exit(1);
            }
        }
    }
    process::exit(0);
}

/// `--target=wasm_wasi`: a plain wasm32-wasip1 module, linked against
/// `libkarac_runtime_wasm.a` (M3 item 4, B-2026-10-22-23). The component
/// model (`--bindings`) and `wasm_browser` are not on v2 yet.
fn is_wasm_wasi(a: &BuildArgs) -> bool {
    a.target == Some("wasm_wasi")
}

/// The output's extension when `-o` does not name it.
fn exe_suffix(a: &BuildArgs) -> &'static str {
    let windows = match crate::target::cross_triple() {
        Some(t) => t.contains("-windows"),
        None => cfg!(windows),
    };
    if is_wasm_wasi(a) {
        ".wasm"
    } else if windows {
        ".exe"
    } else {
        ""
    }
}

/// Refuses, before any pass runs, a `--target` (or `[build].target`) triple
/// no build can produce: a bare-metal one, whose runtime would need the std
/// it lacks, and one LLVM has no backend for. Each was found only at code
/// generation or link, the first with a recipe that cannot work and the
/// second as a raw `error[mir]: llvm:` line (B-2026-11-15-52).
fn refuse_triple(target: Option<&str>, output: OutputMode) {
    let Some(t) = target.filter(|t| !crate::target::is_v1_target_name(t)) else {
        return;
    };
    let msg = if t.starts_with("wasm32-") || t.starts_with("wasm64-") {
        // `--target=wasm32-wasip1` is `wasm_wasi` already (the argument
        // parser maps it); this is any other wasm triple, or one written in
        // `[build].target`, which a native link cannot build
        // (B-2026-11-16-313).
        let threads = if t.contains("threads") {
            " Threaded wasm (shared memory, `--features=wasm-threads`) is not in 0.8."
        } else {
            ""
        };
        format!(
            "error: `{t}` is a wasm triple, which `karac build` does not link as a native \
             triple: a wasm module is built with `--target=wasm_wasi` (wasm32-wasip1, a WASI \
             preview-1 module), the one wasm target in 0.8 (design.md § 16).{threads}"
        )
    } else if t.split('-').any(|c| c == "none" || c == "elf") {
        format!(
            "error: `{t}` is a bare-metal (no_std) target, which is not in v1: the Kāra runtime \
             needs an operating system's std. A build targets `native`, `wasm_wasi` or the triple \
             of an OS (design.md § 16)"
        )
    } else if !triple_is_known(t) {
        format!(
            "error: unknown target `{t}`: not a target name (native, wasm_wasi) and not a triple \
             LLVM knows, such as x86_64-unknown-linux-gnu or aarch64-apple-darwin \
             (design.md § 16)"
        )
    } else {
        return;
    };
    fail_with(&msg, output);
    process::exit(1);
}

#[cfg(feature = "llvm")]
fn triple_is_known(t: &str) -> bool {
    crate::backend::driver::llvm_knows_triple(t)
}

/// A build with no backend stops before code generation, so it does not ask.
#[cfg(not(feature = "llvm"))]
fn triple_is_known(_: &str) -> bool {
    true
}

/// Makes `target`, when it is a triple other than the host's, the triple
/// the build emits and links for.
fn set_cross_triple(target: Option<&str>) {
    if let Some(t) = target.filter(|t| !crate::target::is_v1_target_name(t) && *t != host_triple())
    {
        crate::target::set_cross_triple(t);
    }
}

fn host_triple() -> String {
    crate::build_cache::host_target_triple()
}

/// Makes wasm32-wasip1 the active target for `--target=wasm_wasi`; true
/// when it did (the native CPU baseline then does not apply).
fn set_wasm_target(a: &BuildArgs) -> bool {
    if !is_wasm_wasi(a) {
        return false;
    }
    if let Err(e) = crate::target::set_active_target("wasm_wasi") {
        fail_with(&e, a.output);
        process::exit(1);
    }
    true
}

/// `--enable-hot-swap` (deferred.md § Continuous PGO with Shared-Object
/// Hot-Swap) needs dynamic symbol resolution at run time, so it is refused
/// on a wasm target and on a `[package].profile` that has none.
fn refuse_hot_swap(a: &BuildArgs, profile: Option<manifest::CompileProfile>) {
    if !a.enable_hot_swap {
        return;
    }
    let msg = match profile {
        _ if is_wasm_wasi(a) || a.target.is_some_and(|t| t.starts_with("wasm32-")) => format!(
            "error: --enable-hot-swap is incompatible with --target={} \
             (no dynamic-symbol-resolution machinery on wasm hosts)",
            a.target.unwrap_or("wasm_wasi")
        ),
        Some(p @ (manifest::CompileProfile::Embedded | manifest::CompileProfile::Kernel)) => {
            format!(
                "error: --enable-hot-swap is incompatible with [package].profile = \"{}\" \
                 (no dynamic-symbol-resolution machinery on this profile)",
                p.as_str()
            )
        }
        _ => return,
    };
    fail_with(&msg, a.output);
    process::exit(1);
}

/// The bodies `--enable-hot-swap` calls through `karac_hotswap_table`: the
/// program's own non-generic `pub fn`s at module scope (a generic one has
/// no single symbol to swap), `main` aside.
#[cfg(feature = "llvm")]
fn hot_swap_names(source: &str) -> Vec<String> {
    crate::parse(source)
        .program
        .items
        .iter()
        .filter_map(|item| match item {
            crate::ast::Item::Function(f)
                if f.is_pub
                    && f.generic_params.is_none()
                    && f.self_param.is_none()
                    && f.name != "main" =>
            {
                Some(f.name.clone())
            }
            _ => None,
        })
        .collect()
}

/// A flag `karac build` does not honour in 0.8: refused by name, exit 1.
fn refuse_unsupported(a: &BuildArgs) {
    // A triple is built for (a cross one included); of the v1 names,
    // `native` and `wasm_wasi` are.
    let target = a
        .target
        .filter(|t| *t != "native" && *t != "wasm_wasi" && crate::target::is_v1_target_name(t));
    // B-2026-10-22-21: a feature that went to the archive with the legacy
    // backend is refused by name rather than as an unknown flag.
    let archived_target = match target {
        Some("wasm_browser") => Some("the browser wasm bindings"),
        Some("gpu") => Some("GPU compute"),
        _ => None,
    };
    let refused: Vec<String> = [
        (a.concurrency_report, "--concurrency-report".to_string()),
        (a.simd_report, "--simd-report".to_string()),
        (
            target.is_some() && archived_target.is_none(),
            format!("--target={}", target.unwrap_or("")),
        ),
    ]
    .into_iter()
    .filter_map(|(on, flag)| on.then_some(format!("`{flag}`")))
    .collect();
    let archived: Vec<(String, &str)> = [
        (
            archived_target.is_some(),
            format!("--target={}", target.unwrap_or("")),
            archived_target.unwrap_or(""),
        ),
        (
            // `--bindings=none` asks for the raw core module, which is what
            // the v2 `wasm_wasi` build emits.
            a.bindings
                .is_some_and(|b| !(b == super::BindingsMode::None && is_wasm_wasi(a))),
            "--bindings".to_string(),
            "the wasm component bindings",
        ),
        (
            a.wasm_threads,
            "--features=wasm-threads".to_string(),
            "threaded wasm",
        ),
        (
            a.crate_type != NativeCrateType::Bin,
            "--crate-type".to_string(),
            "the exported C ABI",
        ),
    ]
    .into_iter()
    .filter_map(|(on, flag, feature)| on.then_some((format!("`{flag}`"), feature)))
    .collect();
    let mut lines = Vec::new();
    if !refused.is_empty() {
        lines.push(format!(
            "error: `karac build` does not support {} in 0.8",
            refused.join(", ")
        ));
    }
    for (flag, feature) in archived {
        lines.push(format!(
            "error: {flag} builds {feature}, which is not in 0.8"
        ));
    }
    if !lines.is_empty() {
        fail_with(&lines.join("\n"), a.output);
        process::exit(1);
    }
}

/// `--target-cpu=help` or `--target-features=help`: the active target's
/// CPU and feature tables, then exit 0.
#[cfg(feature = "llvm")]
fn list_cpus_if_asked(a: &BuildArgs) {
    if a.target_cpu == Some("help") || a.target_features == Some("help") {
        crate::backend::driver::print_target_cpu_help();
        process::exit(0);
    }
}

/// A wasm build's CPU and features: the flag, then the env var, over the
/// wasm defaults (`+simd128`, which a `-simd128` after it turns off).
#[cfg(feature = "llvm")]
fn apply_wasm_cpu(a: &BuildArgs) {
    list_cpus_if_asked(a);
    let _ = apply_target_cpu_override(
        a.target_cpu
            .map(str::to_string)
            .or_else(read_target_cpu_env),
    );
    apply_target_features_override(
        a.target_features
            .map(str::to_string)
            .or_else(read_target_features_env),
        None,
    );
}

/// The CPU baseline, as `karac build` sets it: the flag, then
/// `KARAC_TARGET_CPU`, then the manifest's `[profile.release] target-cpu`, then its
/// `cpu-baseline` (`v3` when absent); the feature string likewise.
#[cfg(feature = "llvm")]
fn apply_cpu(
    a: &BuildArgs,
    manifest_field: impl Fn(fn(&manifest::Manifest) -> Option<String>) -> Option<String>,
) {
    list_cpus_if_asked(a);
    let (baseline_cpu, baseline_features) =
        resolve_native_cpu_baseline(manifest_field(|m| m.release_cpu_baseline.clone()).as_deref());
    // A name the user wrote is validated against LLVM's registry, which
    // costs a child karac (`__list-target-cpus`, ~16 ms in release). The
    // baseline's names come from `cpu_baseline_native_override`'s fixed
    // table, every one of them in LLVM 18's registry, so a default build
    // installs them directly (B-2026-10-31-8).
    // `native` is the host's CPU with the host's features, which a feature
    // list the user names then adjusts.
    let host_features = match a
        .target_cpu
        .map(str::to_string)
        .or_else(read_target_cpu_env)
        .or_else(|| manifest_field(|m| m.release_target_cpu.clone()))
    {
        Some(cpu) => apply_target_cpu_override(Some(cpu)),
        None => {
            if let Some(cpu) = baseline_cpu {
                crate::target::set_target_cpu_override(&cpu);
            }
            None
        }
    };
    let named = a
        .target_features
        .map(str::to_string)
        .or_else(read_target_features_env)
        .or_else(|| manifest_field(|m| m.release_target_features.clone()));
    match (host_features, named) {
        (host, Some(features)) => apply_target_features_override(Some(features), host.as_deref()),
        (Some(host), None) => {
            if !host.is_empty() {
                crate::target::set_target_features_override(&host);
            }
        }
        (None, None) => {
            if let Some(features) = baseline_features {
                crate::target::set_target_features_override(&features);
            }
        }
    }
}

/// What a package build's `--output=json` document reports: the package,
/// its entry, the modules the walk found (with each one's platform) and the
/// dependencies' packages. Text mode prints only `Built:` (B-2026-10-31-22).
struct ProjectSummary<'a> {
    name: &'a str,
    edition: &'a str,
    root: &'a std::path::Path,
    walked: &'a walker::WalkResult,
    platform: walker::Platform,
    deps: &'a [module::DepPackageWalk],
}

impl ProjectSummary<'_> {
    fn module_path(m: &walker::WalkedModule) -> String {
        m.path.join(".")
    }

    fn entry(&self) -> &'static str {
        match self.walked.entry {
            walker::EntryKind::Bin => "bin",
            walker::EntryKind::Lib => "lib",
            walker::EntryKind::None => "none",
        }
    }

    /// The summary's fields of the `--output=json` document.
    fn json_fields(&self) -> String {
        let modules = self
            .walked
            .modules
            .iter()
            .map(|m| {
                let role = match m.role {
                    walker::ModuleRole::Ordinary => "ordinary",
                    walker::ModuleRole::Entry => "entry",
                    walker::ModuleRole::Test => "test",
                };
                let platform = m
                    .platform
                    .map_or("null".to_string(), |p| json_string(p.as_suffix()));
                format!(
                    "{{\"path\":{},\"role\":{},\"platform\":{platform},\"file\":{}}}",
                    json_string(&Self::module_path(m)),
                    json_string(role),
                    json_string(&m.file.display().to_string()),
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let deps = self
            .deps
            .iter()
            .map(|d| {
                format!(
                    "{{\"name\":{},\"modules\":{},\"src\":{}}}",
                    json_string(&d.name),
                    d.walked.modules.len(),
                    json_string(&d.walked.src_dir.display().to_string()),
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "\"project\":{},\"edition\":{},\"root\":{},\"target\":{},\"entry\":{},\"modules\":[{modules}],\"deps\":[{deps}],\"diagnostics\":[],",
            json_string(self.name),
            json_string(self.edition),
            json_string(&self.root.display().to_string()),
            json_string(self.platform.as_suffix()),
            json_string(self.entry()),
        )
    }
}

/// Check, build and link the program into `exe`. `KARAC_MIR_OPT=<0..3>` sets
/// the IR optimisation level (2 by default); `KARAC_MIR_LL=<path>` keeps a
/// copy of the IR. `fields` are a package build's summary, for the
/// `--output=json` document.
fn build(
    filename: &str,
    project: Option<super::project_v2::Amalgam>,
    manifest: Option<&manifest::Manifest>,
    a: BuildArgs,
    exe: &str,
    fields: Option<&str>,
) {
    let output = a.output;
    // The backend is abort-only: a panic never unwinds (B-2026-10-25-18).
    if manifest
        .is_some_and(|m| m.profile_config.panic_strategy() == manifest::PanicStrategy::Unwind)
    {
        fail_with(
            "error: `panic = \"unwind\"` is not supported: the backend is abort-only, so \
             a panic never unwinds; remove the `[profile] panic` key or set \
             `panic = \"abort\"`",
            output,
        );
        process::exit(1);
    }
    if a.release {
        // `dbg()`, contracts and the error return trace are stripped from
        // release builds (design.md § `dbg()`, § Contracts, § Error return
        // traces).
        std::env::set_var("KARAC_STRIP_DBG", "1");
        std::env::set_var("KARAC_STRIP_CONTRACTS", "1");
        std::env::set_var("KARAC_STRIP_ERROR_TRACE", "1");
    }
    // The runtime debug metadata: the profile's `runtime_debug_metadata`
    // key, else on in a dev build and off in a release one (design.md
    // § Debugger contract; B-2026-11-05-36).
    let debug_metadata = manifest
        .and_then(|m| match a.release {
            true => m.release_runtime_debug_metadata,
            false => m.dev_runtime_debug_metadata,
        })
        .unwrap_or(!a.release);
    if !debug_metadata {
        std::env::set_var("KARAC_STRIP_DEBUG_METADATA", "1");
    }
    let source = match &project {
        Some(p) => p.text.clone(),
        None => std::fs::read_to_string(filename).unwrap_or_else(|e| {
            fail_with(&format!("error: {filename}: {e}"), output);
            process::exit(1);
        }),
    };
    let check = || {
        let checked = match output {
            OutputMode::Jsonl => super::run_v2::check_v2_streamed(
                filename,
                &source,
                project.as_ref(),
                manifest,
                a.lint_overrides.clone(),
            ),
            _ => super::run_v2::check_v2(
                filename,
                &source,
                project.as_ref(),
                manifest,
                a.lint_overrides.clone(),
                output,
            ),
        };
        if a.monomorphization_budget.is_enabled() {
            enforce_monomorphization_budget(
                &checked,
                project.as_ref(),
                &a.monomorphization_budget,
                output,
            );
        }
        // The check's warnings ride the JSON success object under
        // `diagnostics`, after the batch document's effect fields
        // (B-2026-11-16-46); the stream has already carried them.
        let (head, program_effects) = super::diag_json::effects_fields(&checked);
        let warnings: Vec<String> = match output {
            OutputMode::Text | OutputMode::Jsonl => Vec::new(),
            _ => collect_diagnostics(&checked)
                .entries
                .iter()
                .map(|d| match &project {
                    Some(p) => p.remap_json_text(filename, d),
                    None => d.clone(),
                })
                .collect(),
        };
        // Under `public_effects = "inferred"` the build shows what it
        // inferred for each public function (design.md § Inference and
        // declarations); the JSON document carries it in `head`.
        let inferred = super::public_effects::inferred_summary(&checked).map(|s| match &project {
            Some(p) => p.remap_text(filename, &s),
            None => s,
        });
        (warnings, head, program_effects, inferred)
    };
    crate::mir::interp::set_source_name(filename);
    if let Some(p) = &project {
        p.install();
    }
    // The MIR builder runs a front end of its own, so it lowers the program
    // while the check runs (B-2026-10-31-7).
    #[cfg(feature = "llvm")]
    let ((warnings, head, program_effects, inferred), built_mir) =
        super::run_v2::checked_alongside(check, || {
            crate::mir::lower::build_source_in_order_later(&source)
        });
    #[cfg(not(feature = "llvm"))]
    let (warnings, head, program_effects, inferred) = check();
    // The terminal's summary, on stdout ahead of the `Effects:` line and
    // `Built:` (review-thread rulings 2026-11-23 and 2026-11-24).
    let inferred = inferred.filter(|_| output == OutputMode::Text);
    // The success object is the batch document (design.md § Structured
    // compiler output): its effect fields and `diagnostics`, empty on a clean
    // build (B-2026-11-16-49, review-thread ruling 2026-11-16), after a
    // package's summary and before `output`.
    let fields: Option<String> = (output == OutputMode::Json).then(|| {
        let diagnostics = format!("{head},\"diagnostics\":[{}],", warnings.join(","));
        match fields {
            Some(f) => f.replace("\"diagnostics\":[],", &diagnostics),
            None => diagnostics,
        }
    });
    let fields = fields.as_deref();
    #[cfg(feature = "llvm")]
    {
        super::diag_json::start_codegen_phase();
        let fail = |msg: String| -> ! {
            fail_with(&msg, output);
            process::exit(1);
        };
        let opt = match std::env::var("KARAC_MIR_OPT") {
            Ok(v) => v
                .parse::<u8>()
                .ok()
                .filter(|n| *n <= 3)
                .unwrap_or_else(|| fail(format!("error: KARAC_MIR_OPT={v}: expected 0 to 3"))),
            // `KARAC_OPT_LEVEL`, the documented knob (`karac build --help`):
            // `0` skips the mid-end passes as well as the backend's.
            Err(_) => crate::backend::driver::read_opt_level_env()
                .parse::<u8>()
                .unwrap_or(2),
        };
        let stem = std::path::Path::new(exe)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("main");
        let obj = std::env::temp_dir().join(format!("karac_mir_{}_{stem}.o", process::id()));
        let keep_ll = std::env::var_os("KARAC_MIR_LL").map(std::path::PathBuf::from);
        // Conflicting `par` branches and invalid MIR are refused, as on
        // every MIR backend.
        let checked = |l: crate::mir::lower::Lowered| {
            crate::mir::lower::compiled_check(&l)?;
            Ok(l)
        };
        let (lowered, in_order) = built_mir
            .and_then(|(l, seq)| Ok((checked(l)?, seq)))
            .unwrap_or_else(|e| super::run_v2::refused(&e, output));
        let hot_swap = if a.enable_hot_swap {
            hot_swap_names(&source)
        } else {
            Vec::new()
        };
        // A build with tasks carries its in-order program, which runs on
        // one worker; a hot-swap build swaps the bodies of one program, so
        // it keeps the tasks.
        let built = match in_order {
            Some(seq) if hot_swap.is_empty() => {
                crate::backend::mir_aot::compile_dual_program_object(
                    (&lowered.program, &lowered.tys),
                    || {
                        seq.lower()
                            .and_then(checked)
                            .map_err(|e| super::run_v2::refused(&e, output))
                    },
                    &obj,
                    opt,
                    keep_ll.as_deref(),
                )
            }
            _ => crate::backend::mir_aot::compile_program_object_with(
                &lowered.program,
                &lowered.tys,
                &obj,
                opt,
                keep_ll.as_deref(),
                &hot_swap,
            ),
        }
        .map_err(|e| format!("error[mir]: llvm: {e}"))
        .and_then(|()| {
            let mut t = std::time::Instant::now();
            let r = crate::backend::driver::link_executable(&obj.to_string_lossy(), exe);
            crate::mir::lower::phase_time("link", &mut t);
            // A link failure is the system linker's, not the compiler's
            // (B-2026-11-07-50).
            r.map_err(|e| format!("error[link]: {e}"))
        });
        let _ = std::fs::remove_file(&obj);
        if let Err(e) = built {
            fail(e);
        }
        match output {
            OutputMode::Text => {
                // Under `public_effects = "inferred"`, each public function's
                // inferred set, then the program's effect summary, the
                // inferred set of `main`, on the line before `Built:`
                // (design.md § Inference and declarations; B-2026-11-22-39,
                // review rulings 2026-11-22 and 2026-11-24).
                if let Some(s) = &inferred {
                    print!("{s}");
                }
                if let Some(line) = effects_line(&program_effects) {
                    println!("{line}");
                }
                println!("Built: {exe}")
            }
            OutputMode::Jsonl => {
                super::diag_json::close_held_stream(
                    None,
                    &format!(",\"output\":{}", json_string(exe)),
                );
            }
            OutputMode::Json => println!(
                "{{\"status\":\"ok\",{}\"output\":{}}}",
                fields.unwrap_or(""),
                json_string(exe)
            ),
        }
    }
    // Without the llvm feature there is no code generator: the check above
    // is the whole build, as on the legacy path.
    // A package build's document still reports the package.
    #[cfg(not(feature = "llvm"))]
    if let Some(f) = fields {
        println!("{{\"status\":\"ok\",{}}}", f.trim_end_matches(','));
    }
    #[cfg(not(feature = "llvm"))]
    if let Some(s) = &inferred {
        print!("{s}");
    }
    // The program's effect summary is established by the check, so it
    // prints here too; only `Built:` waits for a code generator.
    #[cfg(not(feature = "llvm"))]
    if output == OutputMode::Text {
        if let Some(line) = effects_line(&program_effects) {
            println!("{line}");
        }
    }
    #[cfg(not(feature = "llvm"))]
    if output == OutputMode::Jsonl {
        super::diag_json::close_held_stream(None, "");
    }
    #[cfg(not(feature = "llvm"))]
    eprintln!(
        "note: karac build requires the llvm feature; {filename} type-checked but no \
         executable was produced (wanted at {exe})."
    );
}

/// A build error: the message as written in text mode (it names its own
/// `error:` prefix), the build-error object under `--output=json`/`jsonl`.
fn fail_with(msg: &str, output: OutputMode) {
    match output {
        OutputMode::Text => eprintln!("{msg}"),
        _ => emit_build_error(msg, output),
    }
}

/// `--monomorphization-budget` after the check, as legacy enforced it: each
/// generic whose instantiations meet a threshold is reported on stderr as
/// `warning[monomorphization-budget]` or `error[…]`, and an error fails the
/// build before code generation (in JSON mode with a diagnostics envelope on
/// stdout). B-2026-10-23-16.
fn enforce_monomorphization_budget(
    pipeline: &Pipeline,
    project: Option<&super::project_v2::Amalgam>,
    budget: &crate::monomorphization::MonomorphizationBudget,
    output: OutputMode,
) {
    use crate::monomorphization::{BudgetLevel, BudgetViolation};

    let Some(tc) = pipeline.typed.as_ref() else {
        return;
    };
    let table =
        crate::monomorphization::analyze(&pipeline.parsed.program, tc, pipeline.effects.as_ref());
    let violations = table.budget_violations(budget);
    if violations.is_empty() {
        return;
    }
    let at = |v: &BudgetViolation| {
        let place = format!("{}:{}:{}", pipeline.filename, v.site.line, v.site.column);
        match project {
            Some(a) => a.remap_text(&pipeline.filename, &place),
            None => place,
        }
    };
    for v in &violations {
        let kind = match v.level {
            BudgetLevel::Error => "error",
            BudgetLevel::Warning => "warning",
        };
        eprintln!(
            "{kind}[monomorphization-budget]: {}: generic `{}` has {} instantiations (limit {})",
            at(v),
            v.generic,
            v.count,
            v.threshold
        );
    }
    let errors: Vec<&BudgetViolation> = violations
        .iter()
        .filter(|v| v.level == BudgetLevel::Error)
        .collect();
    if errors.is_empty() {
        return;
    }
    if output != OutputMode::Text {
        let diags: Vec<String> = errors
            .iter()
            .map(|v| {
                format!(
                    "{{\"severity\":\"error\",\"phase\":\"monomorphization-budget\",\"concept\":\"generics/monomorphization\",\"generic\":{},\"count\":{},\"limit\":{},\"site\":{}}}",
                    json_string(&v.generic),
                    v.count,
                    v.threshold,
                    json_string(&at(v)),
                )
            })
            .collect();
        println!(
            "{{\"status\":\"error\",\"diagnostics\":[{}]}}",
            diags.join(",")
        );
    }
    process::exit(1);
}

/// The terminal effect summary of a build: `Effects: a, b` sorted by effect
/// then resource, or `Effects: none`, from `program_effects`' JSON list;
/// nothing when the set was not established (`null`).
fn effects_line(program_effects: &str) -> Option<String> {
    let mut list: Vec<String> =
        serde_json::from_str::<Option<Vec<String>>>(program_effects).ok()??;
    list.sort_by(|a, b| {
        let split = |s: &str| {
            let (v, r) = s.split_once('(').unwrap_or((s, ""));
            (v.to_string(), r.trim_end_matches(')').to_string())
        };
        split(a).cmp(&split(b))
    });
    Some(if list.is_empty() {
        "Effects: none".to_string()
    } else {
        format!("Effects: {}", list.join(", "))
    })
}
