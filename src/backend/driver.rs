//! Target-machine setup and linker invocation, shared by the MIR backend
//! and legacy codegen (moved out of `codegen/driver.rs` for B-2026-10-22-24;
//! legacy's optimization pipeline stayed there).
//!
//! Houses the `link_executable*` public API, runtime-archive selection,
//! `create_target_machine` and the CPU/feature validation, and the
//! opt-level env reader.

use inkwell::attributes::AttributeLoc;
use inkwell::context::Context;
use inkwell::module::Module;
use inkwell::targets::{CodeModel, InitializationConfig, RelocMode, Target, TargetMachine};
use inkwell::OptimizationLevel;

/// Link an object file into an executable using the system C compiler.
///
/// Also statically links the Kāra runtime library (`libkarac_runtime.a`) and
/// pulls in pthread. The runtime path is resolved from (in order):
///   1. `KARAC_RUNTIME` env var (absolute path to `libkarac_runtime.a`).
///   2. Installed distribution: `<karac-binary-dir>/../lib/libkarac_runtime.a`.
///   3. Development fallback: `<workspace>/target/release/libkarac_runtime.a`.
///
/// See design.md § Runtime Distribution.
pub fn link_executable(obj_path: &str, exe_path: &str) -> Result<(), String> {
    link_executable_exports(obj_path, exe_path, &[])
}

/// As [`link_executable`], but surfacing the discovered WASM entry-point
/// exports (phase-10 "WASM entry-point discovery") as `--export=<name>`
/// wasm-ld arguments. `wasm_exports` is ignored on native targets (which
/// have no module-export concept); the WASM build paths in `cli.rs` pass
/// the [`crate::wasm_exports::collect_wasm_exports`] result here.
pub fn link_executable_exports(
    obj_path: &str,
    exe_path: &str,
    wasm_exports: &[String],
) -> Result<(), String> {
    if crate::target::active_target_is_wasm() {
        return link_wasm_executable(obj_path, exe_path, wasm_exports);
    }
    link_executable_impl(obj_path, exe_path, &[])
}

/// Merges the codegen units' wasm objects `parts` into the one object
/// `obj` the link takes (`wasm-ld -r`), as `cc -r` does natively
/// (`mir_aot/split.rs`).
pub(crate) fn wasm_partial_link(
    obj: &std::path::Path,
    parts: &[std::path::PathBuf],
) -> Result<(), String> {
    let (_, lld) = resolve_wasi_self_contained_dir("wasm32-wasip1")?;
    let (linker, flavor_args) = resolve_wasm_linker(lld)?;
    let out = std::process::Command::new(&linker)
        .args(&flavor_args)
        .arg("-r")
        .arg("-o")
        .arg(obj)
        .args(parts)
        .output()
        .map_err(|e| format!("{} -r: {e}", linker.display()))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format_wasm_link_error("wasm-ld -r failed", &out.stderr))
    }
}

/// Link a wasm32 object into a WASI command module (phase-10 WASM build
/// path, `--target=wasm_wasi` and `--target=wasm_browser` — browser
/// modules are wasip1 modules whose WASI surface the generated JS glue
/// polyfills; `host fn` imports stay undefined here by design, carrying
/// explicit `wasm-import-module` attributes that wasm-ld turns into
/// import entries instead of undefined-symbol errors).
///
/// Inputs, in link order:
///   1. `crt1-command.o` — wasi-libc's `_start` (enters at the
///      `__main_void` shim codegen emitted; see `emit_wasm_entry_shim`).
///   2. The karac-emitted object.
///   3. `libkarac_runtime_wasm.a` — the runtime built
///      `--no-default-features --target wasm32-wasip1` (see
///      [`resolve_wasm_runtime_path`]).
///   4. `libc.a` — wasi-libc, from the Rust toolchain's self-contained
///      sysroot for `wasm32-wasip1` (karac already requires the Rust
///      toolchain to build the runtime archive, so reusing its sysroot
///      adds no new dependency; no wasi-sdk install needed).
///
/// `wasm-ld` garbage-collects unreferenced sections by default, so the
/// runtime archive's unused subsystems cost nothing — same effect as
/// the native path's `-dead_strip`. Stack: [`crate::target::wasm_stack_bytes`] (8 MiB
/// unless `--wasm-stack-size` says otherwise), placed before globals
/// (`--stack-first`) so overflow traps instead of silently corrupting the
/// data section.
fn link_wasm_executable(
    obj_path: &str,
    exe_path: &str,
    wasm_exports: &[String],
) -> Result<(), String> {
    let (sysroot, lld) = resolve_wasi_self_contained_dir("wasm32-wasip1")?;
    let (linker, flavor_args) = resolve_wasm_linker(lld)?;
    let crt1 = sysroot.join("crt1-command.o");
    let libc = sysroot.join("libc.a");
    for (what, p) in [("crt1-command.o", &crt1), ("libc.a", &libc)] {
        if !p.exists() {
            return Err(format!(
                "{} not found at {} — reinstall the wasm32-wasip1 target \
                 (`rustup target add wasm32-wasip1`)",
                what,
                p.display()
            ));
        }
    }
    let runtime_path = resolve_wasm_runtime_path(false, wasm_special_archive(obj_path))?;

    let mut cmd = std::process::Command::new(&linker);
    cmd.args(&flavor_args);
    cmd.arg(&crt1);
    cmd.arg(obj_path);
    cmd.arg(&runtime_path);
    cmd.arg(&libc);
    let stack = format!("stack-size={}", crate::target::wasm_stack_bytes());
    cmd.args(["-z", &stack, "--stack-first"]);
    // Phase-10 WASM entry-point discovery: surface each `pub fn` tagged
    // for this target as a wasm module export (`crate::wasm_exports`).
    // `pub` already gives them external linkage; `--export=` keeps them
    // through wasm-ld's default section GC and lists them as exports.
    append_wasm_export_flags(&mut cmd, wasm_exports);
    // Rich-export builds (browser + component) need the canonical-ABI
    // allocator surfaced so the host can lower variable-length data
    // (strings/lists) into our linear memory — `wasm-tools component new`
    // on the component path, the JS glue on the browser path (sub-slices
    // D/E). Harmless when unused; the symbol lives in the wasm runtime
    // archive (`runtime/wasm_alloc.rs`).
    if crate::target::wasm_export_marshalling() {
        cmd.arg("--export=cabi_realloc");
    }
    append_wasm_strip_flag(&mut cmd);
    cmd.args(["-o", exe_path]);

    let output = cmd
        .output()
        .map_err(|e| format!("Failed to invoke {}: {}", linker.display(), e))?;
    if !output.status.success() {
        return Err(format_wasm_link_error("wasm-ld failed", &output.stderr));
    }
    // A call whose signature disagrees with its definition links as an
    // `unreachable` stub and traps at run time; refuse it here instead
    // (B-2026-10-22-23).
    if String::from_utf8_lossy(&output.stderr).contains("function signature mismatch") {
        return Err(format_wasm_link_error(
            "wasm-ld: a call does not match its definition",
            &output.stderr,
        ));
    }
    Ok(())
}

/// Format a wasm-ld failure, appending an actionable hint when the stderr
/// shows the linker↔wasi-libc version-drift symptom (B-2026-07-17-5): an
/// undefined reference to a linker-synthesized symbol (`__wasm_first_page_end`
/// / `__wasm_init_memory`) that only a newer LLD provides but the resolved
/// linker does not, pulled in from the toolchain's own dlmalloc. karac now
/// defaults to the version-matched rustup `rust-lld`, so this only fires when
/// `KARAC_WASM_LD` points at a stale system `wasm-ld` (or on a non-rustup
/// setup); the hint names the fix either way.
fn format_wasm_link_error(context: &str, stderr: &[u8]) -> String {
    let s = String::from_utf8_lossy(stderr);
    let mut msg = format!("{context}: {s}");
    if s.contains("__wasm_first_page_end") || s.contains("__wasm_init_memory") {
        msg.push_str(
            "\nhint: the resolved wasm linker is older than the active rustup \
             toolchain's wasi-libc (the `__wasm_first_page_end` undefined symbol \
             is the tell). karac defaults to the toolchain's version-matched \
             `rust-lld`; if you set KARAC_WASM_LD to a system `wasm-ld`, unset it \
             — or point it at the rustup gcc-ld wasm-ld under \
             `$(rustc --print sysroot)/lib/rustlib/<host>/bin/gcc-ld/wasm-ld`.",
        );
    }
    msg
}

/// Link a wasm32 object into a **shared-memory threaded** WASI command
/// module — the second artifact of a `--features wasm-threads` build
/// (phase-10 "WASM concurrency lowering — `--features wasm-threads`
/// opt-in"). Differences from [`link_wasm_executable`]:
///
///   - Sysroot + crt1 + libc come from the **`wasm32-wasip1-threads`**
///     self-contained dir — the only rustup-shipped wasi-libc built with
///     `+atomics`/`+bulk-memory` (wasm-ld refuses `--shared-memory`
///     against any object lacking them) and the one whose pthreads ride
///     the wasi-threads ABI (`wasi.thread-spawn` import /
///     `wasi_thread_start` export, serviced by the JS glue's Web
///     Workers).
///   - Runtime archive is `libkarac_runtime_wasm_threads.a` (the
///     `--features wasm-threads` build — pool-backed scheduler).
///   - `--import-memory --export-memory --shared-memory
///     --max-memory=<bytes>`: shared memories must be imported (the glue
///     creates the `WebAssembly.Memory({shared: true})` and hands it to
///     every worker instantiation) and must declare a maximum.
///     `--export-memory` re-exports the import so the glue's existing
///     `instance.exports.memory` reads keep working. This flag set
///     mirrors rustc's own wasm32-wasip1-threads link line (verified via
///     `--print link-args`); rust-lld auto-handles the TLS exports
///     (`__wasm_init_tls` & co.) under `--shared-memory`, no extra
///     flags.
///
/// `max_memory_bytes` comes from the manifest's `[wasm]
/// max-memory-pages` knob (default 16384 pages = 1 GiB — rustc's own
/// default for this target) via the CLI layer.
pub fn link_wasm_executable_threaded(
    obj_path: &str,
    exe_path: &str,
    max_memory_bytes: u64,
    wasm_exports: &[String],
) -> Result<(), String> {
    let (sysroot, lld) = resolve_wasi_self_contained_dir("wasm32-wasip1-threads")?;
    let (linker, flavor_args) = resolve_wasm_linker(lld)?;
    let crt1 = sysroot.join("crt1-command.o");
    let libc = sysroot.join("libc.a");
    for (what, p) in [("crt1-command.o", &crt1), ("libc.a", &libc)] {
        if !p.exists() {
            return Err(format!(
                "{} not found at {} — reinstall the wasm32-wasip1-threads target \
                 (`rustup target add wasm32-wasip1-threads`)",
                what,
                p.display()
            ));
        }
    }
    let runtime_path = resolve_wasm_runtime_path(true, wasm_special_archive(obj_path))?;

    let mut cmd = std::process::Command::new(&linker);
    cmd.args(&flavor_args);
    cmd.arg(&crt1);
    cmd.arg(obj_path);
    cmd.arg(&runtime_path);
    cmd.arg(&libc);
    let stack = format!("stack-size={}", crate::target::wasm_stack_bytes());
    cmd.args([
        "-z",
        &stack,
        "--stack-first",
        "--import-memory",
        "--export-memory",
        "--shared-memory",
        &format!("--max-memory={max_memory_bytes}"),
        // Host-async channel producers (phase-10 `std.web.time.*`): the glue
        // stands up a second main-thread "service" instance over the shared
        // memory whose only job is to send into a channel from a host event
        // callback (`setTimeout` etc.) and wake the worker parked in `recv`.
        // These two externs are otherwise internal (not user-callable wasm
        // exports), so surface them explicitly. Harmless for programs that
        // never use timers — the symbols are already linked from the archive.
        "--export=karac_runtime_channel_send",
        // B-2026-09-25-36 — the glue's producers send through the
        // non-panicking `try_send`, so a host stream that outlives the
        // guest's receiver stops instead of aborting the instance.
        "--export=karac_runtime_channel_try_send",
        "--export=karac_runtime_channel_drop_sender",
        // `animation_frames` backpressure: the rAF service callback probes the
        // channel depth so it feeds at most one un-drained `()` tick per loop
        // (a slow consumer drops backlog instead of accumulating frame lag).
        // Service-instance-only, so surface it explicitly like the two above.
        "--export=karac_runtime_channel_pending",
        // The service instance never runs `_start`/`wasi_thread_start`, so
        // its `__stack_pointer` still aliases the primary worker's stack.
        // The glue retargets it to a dedicated scratch buffer (top from
        // `karac_runtime_service_stack_top`) right after instantiation, so
        // a timer-callback `channel_send` can't clobber the parked worker's
        // live frames. Both must be exported for the glue to reach them.
        "--export=__stack_pointer",
        "--export=karac_runtime_service_stack_top",
        // Non-unit event-data producers (`std.web.events.*`, `Channel[T]` for
        // `T != ()`): the service callback marshals an event payload into this
        // scratch buffer in shared memory before `channel_send` copies it onto
        // the queue. Service-instance-only (JS reaches it, no wasm caller), so
        // — like the channel/stack externs above — wasm-ld would dead-strip it
        // without an explicit `--export`. Harmless for programs that use no
        // event-data producer; the symbol is already linked from the archive.
        "--export=karac_runtime_event_scratch",
        // Proxied-exports mode (`instantiateThreaded`, B-2026-07-20-13): the
        // exports worker must run the crt's runtime init WITHOUT `_start` —
        // an export-only program's `main` is an undefined-weak that traps
        // `unreachable` if reached, and `_start` = init_tp + ctors + main.
        // Surface the two init pieces so the glue can call exactly them:
        // `__wasi_init_tp` (main thread's thread pointer / TLS — pthread
        // futexes hang without it) and `__wasm_call_ctors`.
        "--export=__wasi_init_tp",
        "--export=__wasm_call_ctors",
    ]);
    // Phase-10 WASM entry-point discovery — same per-target `pub fn`
    // exports as the sequential path (see [`link_wasm_executable`]).
    append_wasm_export_flags(&mut cmd, wasm_exports);
    append_wasm_strip_flag(&mut cmd);
    cmd.args(["-o", exe_path]);

    let output = cmd
        .output()
        .map_err(|e| format!("Failed to invoke {}: {}", linker.display(), e))?;
    if !output.status.success() {
        return Err(format_wasm_link_error(
            "wasm-ld (threaded) failed",
            &output.stderr,
        ));
    }
    Ok(())
}

/// Append a `--export=<name>` wasm-ld argument for each discovered WASM
/// export entry point (phase-10 "WASM entry-point discovery"). The
/// symbols already have external linkage (they are `pub fn`s); `--export`
/// both pins them through wasm-ld's default dead-section GC and lists
/// them in the module's export section so JS / a component host can call
/// them. No-op for programs with no tagged exports.
/// The wasm half of the native link's `strip -x` (B-2026-11-21-18): wasm-ld
/// keeps the objects' `.debug_*` sections, which are most of a module (a
/// hello was 964526 B with them), so the final link drops them with
/// `--strip-debug`. The module's exports and its `name` section stay, so a
/// trap still names its function. `KARAC_WASM_KEEP_DEBUG=1` keeps the DWARF
/// for a debugger, and so does a build that asked for debug info
/// (`KARAC_DEBUG_INFO`), as the native strip is skipped for one
/// (B-2026-07-27-4).
fn append_wasm_strip_flag(cmd: &mut std::process::Command) {
    let keep = matches!(std::env::var("KARAC_WASM_KEEP_DEBUG"), Ok(v) if v != "0");
    if !keep && !debug_info_requested() {
        cmd.arg("--strip-debug");
    }
}

fn append_wasm_export_flags(cmd: &mut std::process::Command, wasm_exports: &[String]) {
    for name in wasm_exports {
        cmd.arg(format!("--export={name}"));
    }
}

/// Locate a wasm-capable linker. Resolution order:
///   1. `KARAC_WASM_LD` env var — honored verbatim (mirror of
///      `KARAC_RUNTIME`'s contract).
///   2. `matched`: the `rust-lld` of the toolchain whose wasi-libc
///      [`resolve_wasi_self_contained_dir`] picked — the version-matched
///      linker for that libc, so the two cannot drift apart the way a
///      system linker can (B-2026-07-17-5: after `rustup update` a newer
///      wasi-libc's dlmalloc references `__wasm_first_page_end`, a symbol
///      only newer LLD synthesizes, and Ubuntu's PATH `wasm-ld` 18.1.3
///      fails with a cryptic undefined-symbol error).
///   3. The active Rust toolchain's `rust-lld`, then the one of the
///      toolchain karac was built with. `rust-lld -flavor wasm` IS lld's
///      wasm driver, and every rustup toolchain has it, wasm target or
///      not, which is what a release bundle's own wasi-libc links with.
///   4. `wasm-ld` on `PATH` (fallback for a non-rustup toolchain).
///   5. Homebrew LLVM's `wasm-ld` (macOS: Apple's toolchain ships no
///      wasm backend driver, brew's llvm/llvm@23 do).
///
/// Returns the command plus any prefix args the flavor needs.
fn resolve_wasm_linker(
    matched: Option<std::path::PathBuf>,
) -> Result<(std::path::PathBuf, Vec<String>), String> {
    if let Some(p) = std::env::var_os("KARAC_WASM_LD") {
        return Ok((std::path::PathBuf::from(p), vec![]));
    }
    let lld_flavor = || vec!["-flavor".to_string(), "wasm".to_string()];
    let active = active_rust_toolchain().map(|(sysroot, host)| rust_lld(&sysroot, &host));
    let built = build_rust_toolchain().map(|(sysroot, host)| rust_lld(&sysroot, &host));
    for lld in [matched, active, built].into_iter().flatten() {
        if lld.exists() {
            return Ok((lld, lld_flavor()));
        }
    }
    // PATH probe: `wasm-ld --version` exiting zero is the existence check.
    let on_path = std::process::Command::new("wasm-ld")
        .arg("--version")
        .output();
    if matches!(on_path, Ok(ref o) if o.status.success()) {
        return Ok((std::path::PathBuf::from("wasm-ld"), vec![]));
    }
    for brew in [
        "/opt/homebrew/opt/llvm/bin/wasm-ld",
        "/opt/homebrew/opt/llvm@23/bin/wasm-ld",
        "/usr/local/opt/llvm/bin/wasm-ld",
        "/usr/local/opt/llvm@23/bin/wasm-ld",
    ] {
        if std::path::Path::new(brew).exists() {
            return Ok((std::path::PathBuf::from(brew), vec![]));
        }
    }
    Err(
        "no wasm linker found: install Rust through rustup (its `rust-lld` links wasm, no \
         wasm target needed), or LLVM's `wasm-ld` 20 or newer on PATH, or set KARAC_WASM_LD"
            .to_string(),
    )
}

/// `<sysroot>/lib/rustlib/<host>/bin/rust-lld`.
fn rust_lld(sysroot: &std::path::Path, host: &str) -> std::path::PathBuf {
    sysroot.join("lib/rustlib").join(host).join("bin/rust-lld")
}

/// The sysroot and host triple of the `rustc` on PATH, when there is one.
fn active_rust_toolchain() -> Option<(std::path::PathBuf, String)> {
    let sysroot = rustc_print(&["--print", "sysroot"]).ok()?;
    let host = rustc_host_triple().ok()?;
    Some((
        std::path::PathBuf::from(sysroot.trim()),
        host.trim().to_string(),
    ))
}

/// The sysroot and host triple of the toolchain that built karac
/// (build.rs), while that sysroot is still on disk.
fn build_rust_toolchain() -> Option<(std::path::PathBuf, String)> {
    let sysroot = std::path::PathBuf::from(env!("KARAC_BUILD_RUST_SYSROOT"));
    let host = env!("KARAC_BUILD_RUST_HOST");
    (!host.is_empty() && sysroot.is_dir()).then(|| (sysroot, host.to_string()))
}

/// The wasi sysroot for a wasm triple — the directory holding
/// `crt1-command.o` and wasi-libc's `libc.a` — with the `rust-lld` that
/// matches it, when it came from a Rust toolchain. `wasm32-wasip1` for the
/// sequential module; `wasm32-wasip1-threads` for the threaded one (its
/// libc is built with atomics + pthreads-over-wasi-threads — the two are
/// not interchangeable under `--shared-memory`). Tried in order:
///   1. A release bundle's `<karac-bin-dir>/../lib/<triple>/`, next to its
///      wasm runtime archives (`scripts/package-release.sh`).
///   2. The `rustc` on PATH: `<target-libdir>/self-contained`, when that
///      toolchain has the target.
///   3. The toolchain karac was built with, which the repository's
///      `rust-toolchain.toml` gives both targets: a shell outside the
///      repository resolves `rustc` to the user's default toolchain, which
///      need not have them (B-2026-11-05-12).
fn resolve_wasi_self_contained_dir(
    triple: &str,
) -> Result<(std::path::PathBuf, Option<std::path::PathBuf>), String> {
    let has_libc =
        |d: &std::path::Path| d.join("crt1-command.o").is_file() && d.join("libc.a").is_file();
    if let Some(bin_dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.to_path_buf()))
    {
        let bundled = bin_dir.join("../lib").join(triple);
        if has_libc(&bundled) {
            return Ok((bundled, None));
        }
    }
    let mut tried = Vec::new();
    if let Some((sysroot, host)) = active_rust_toolchain() {
        // `--print target-libdir` names the directory whether or not the
        // target is installed.
        let dir = match rustc_print(&["--print", "target-libdir", "--target", triple]) {
            Ok(libdir) => std::path::Path::new(libdir.trim()).join("self-contained"),
            Err(_) => sysroot
                .join("lib/rustlib")
                .join(triple)
                .join("lib/self-contained"),
        };
        if has_libc(&dir) {
            return Ok((dir, Some(rust_lld(&sysroot, &host))));
        }
        tried.push(dir);
    }
    if let Some((sysroot, host)) = build_rust_toolchain() {
        let dir = sysroot
            .join("lib/rustlib")
            .join(triple)
            .join("lib/self-contained");
        if has_libc(&dir) {
            return Ok((dir, Some(rust_lld(&sysroot, &host))));
        }
        tried.push(dir);
    }
    let tried: Vec<String> = tried.iter().map(|d| d.display().to_string()).collect();
    Err(format!(
        "{triple} wasi-libc not found{} — install it with `rustup target add {triple}`",
        if tried.is_empty() {
            String::new()
        } else {
            format!(" (looked in {})", tried.join(", "))
        }
    ))
}

fn rustc_print(args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new("rustc")
        .args(args)
        .output()
        .map_err(|e| format!("failed to invoke rustc {}: {}", args.join(" "), e))?;
    if !out.status.success() {
        return Err(format!(
            "rustc {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn rustc_host_triple() -> Result<String, String> {
    let verbose = rustc_print(&["-vV"])?;
    verbose
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .map(|s| s.to_string())
        .ok_or_else(|| "rustc -vV printed no host line".to_string())
}

/// Resolve a wasm runtime archive. Mirrors [`resolve_runtime_path`]'s
/// tiers with the `_wasm` / `_wasm_threads` artifact name, plus the
/// cargo target-dir location as a dev convenience (where the documented
/// build command leaves it before the `cp` step):
///   1. `KARAC_RUNTIME` — verbatim, same contract as native.
///   2. Installed: `<karac-bin-dir>/../lib/libkarac_runtime_wasm[_threads].a`.
///   3. Dev: `<workspace>/target/release/libkarac_runtime_wasm[_threads].a`.
///   4. Dev: `<workspace>/target/<wasm-triple>/release/libkarac_runtime.a`.
///
/// `threaded` selects the `--features wasm-threads` archive built for
/// `wasm32-wasip1-threads` (pool-backed scheduler, atomics-clean
/// objects) — the sequential and threaded archives are never
/// interchangeable: wasm-ld rejects the sequential one under
/// `--shared-memory` (no atomics features) and the threaded one without
/// it (shared-memory objects need the threaded link).
fn resolve_wasm_runtime_path(threaded: bool, special: SpecialArchive) -> Result<String, String> {
    if let Ok(p) = std::env::var("KARAC_RUNTIME") {
        return Ok(p);
    }
    if special != SpecialArchive::None {
        return resolve_wasm_opt_in_archive(threaded, special);
    }
    let (installed_name, dev_rels, recipe): (_, [&str; 2], _) = if threaded {
        (
            "../lib/libkarac_runtime_wasm_threads.a",
            [
                "target/release/libkarac_runtime_wasm_threads.a",
                "target/wasm32-wasip1-threads/release/libkarac_runtime.a",
            ],
            "libkarac_runtime_wasm_threads.a not found; set KARAC_RUNTIME or build it: \
             `cargo rustc -p karac-runtime --release --target wasm32-wasip1-threads \
             --no-default-features --features wasm-threads --crate-type staticlib` then copy \
             target/wasm32-wasip1-threads/release/libkarac_runtime.a to \
             target/release/libkarac_runtime_wasm_threads.a (see CLAUDE.md / design.md § \
             Runtime Distribution)",
        )
    } else {
        (
            "../lib/libkarac_runtime_wasm.a",
            [
                "target/release/libkarac_runtime_wasm.a",
                "target/wasm32-wasip1/release/libkarac_runtime.a",
            ],
            "libkarac_runtime_wasm.a not found; set KARAC_RUNTIME or build it: \
             `cargo rustc -p karac-runtime --release --target wasm32-wasip1 \
             --no-default-features --crate-type staticlib` then copy \
             target/wasm32-wasip1/release/libkarac_runtime.a to \
             target/release/libkarac_runtime_wasm.a (see CLAUDE.md / design.md § \
             Runtime Distribution)",
        )
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            let installed = bin_dir.join(installed_name);
            if installed.exists() {
                return Ok(installed.to_string_lossy().into_owned());
            }
        }
    }
    let dev_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for rel in dev_rels {
        let p = dev_root.join(rel);
        if p.exists() {
            return Ok(p.to_string_lossy().into_owned());
        }
    }
    Err(recipe.to_string())
}

/// The opt-in family a wasm object needs, if any: `karac_regex_*` takes the
/// regex archive, `karac_unicode_*` the Unicode one, and both the archive
/// built with both features, as the native choice does (B-2026-12-04-16).
/// Both are pure computation, so they ship on `wasm_wasi` like the rest of
/// the runtime (B-2026-11-13-1); the GPU and Arrow families have no wasm
/// build and keep the plain archive.
fn wasm_special_archive(obj_path: &str) -> SpecialArchive {
    let nm = nm_listing(obj_path);
    let nm = nm.as_deref();
    match (object_references_regex(nm), object_references_unicode(nm)) {
        (true, true) => SpecialArchive::RegexUnicode,
        (true, false) => SpecialArchive::Regex,
        (false, true) => SpecialArchive::Unicode,
        (false, false) => SpecialArchive::None,
    }
}

/// The wasm opt-in archive's file name: `libkarac_runtime_wasm_<family>.a`,
/// or `libkarac_runtime_wasm_threads_<family>.a` for the threaded build.
fn wasm_opt_in_archive_name(threaded: bool, special: SpecialArchive) -> Option<String> {
    let family = match special {
        SpecialArchive::Regex => "regex",
        SpecialArchive::Unicode => "unicode",
        SpecialArchive::RegexUnicode => "regex_unicode",
        _ => return None,
    };
    let base = if threaded {
        "libkarac_runtime_wasm_threads"
    } else {
        "libkarac_runtime_wasm"
    };
    Some(format!("{base}_{family}.a"))
}

/// Resolve a wasm opt-in archive: installed `<bin>/../lib/`, then dev
/// `target/release/`. Only the renamed file counts: the cargo target dir's
/// `libkarac_runtime.a` is whichever wasm build ran last. A missing one fails
/// here with its recipe, as the native opt-ins do, instead of as a bare
/// wasm-ld `undefined symbol`.
fn resolve_wasm_opt_in_archive(threaded: bool, special: SpecialArchive) -> Result<String, String> {
    let Some(name) = wasm_opt_in_archive_name(threaded, special) else {
        return resolve_wasm_runtime_path(threaded, SpecialArchive::None);
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            let installed = bin_dir.join("../lib").join(&name);
            if installed.exists() {
                return Ok(installed.to_string_lossy().into_owned());
            }
        }
    }
    let dev = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target/release")
        .join(&name);
    if dev.exists() {
        return Ok(dev.to_string_lossy().into_owned());
    }
    Err(wasm_opt_in_recipe(threaded, special, &name))
}

fn wasm_opt_in_recipe(threaded: bool, special: SpecialArchive, name: &str) -> String {
    let (what, feature, carries) = match special {
        SpecialArchive::Regex => (
            "uses `Regex.compile` / `is_match`",
            "regex",
            "the `regex` crate",
        ),
        SpecialArchive::RegexUnicode => (
            "both uses `Regex` and calls `String.normalize(form)`",
            "regex,unicode",
            "the `regex` crate and the ICU normalization tables",
        ),
        _ => (
            "calls `String.normalize(form)`",
            "unicode",
            "the ICU normalization tables",
        ),
    };
    let (triple, features, plain) = if threaded {
        (
            "wasm32-wasip1-threads",
            format!("wasm-threads,{feature}"),
            " --features wasm-threads",
        )
    } else {
        ("wasm32-wasip1", feature.to_string(), "")
    };
    format!(
        "this program {what}, which on wasm needs the runtime archive `{name}` — not found. \
         Build it with `cargo rustc -p karac-runtime --release --target {triple} \
         --no-default-features --features {features} --crate-type staticlib` then `cp \
         target/{triple}/release/libkarac_runtime.a target/release/{name}`, and re-run the \
         plain `--target {triple} --no-default-features{plain}` build afterward so the cargo \
         target dir holds the plain archive again. Or set KARAC_RUNTIME to an explicit archive \
         path. It carries {carries}, so it is opt-in: only programs that use it link it."
    )
}

/// Link like [`link_executable`], but prepend extra flags to the `cc` invocation
/// (e.g. `-fsanitize=address`). Used by the memory-behavior E2E test harness to
/// run Kāra-compiled binaries under AddressSanitizer.
///
/// ASAN/LSAN interpose libc `malloc`/`free` globally, so the statically linked
/// `libkarac_runtime.a` does not need to be rebuilt with sanitizer flags for
/// leak detection from Kāra-emitted IR to work.
///
/// KNOW WHAT THIS BUYS, because the corpus that depends on it is large enough
/// that the limit matters (B-2026-08-26-12). The sanitizer is LINKED IN, never
/// COMPILED IN — neither the runtime archive nor the Kāra-emitted object is
/// instrumented — and ASAN's shadow-memory checks live in instrumented code.
/// So the harness gates exactly the faults that cross the allocator boundary:
/// double free, invalid free, and (with LSan) leaks. A use-after-free ACCESS
/// from emitted code is invisible: nothing checks the shadow map on that load
/// or store. That is not a runtime-code-only caveat, which an earlier version
/// of this comment implied by saying the harness "focuses on codegen-emitted
/// heap operations" — it applies to codegen's own output just as squarely.
///
/// The practical consequence: a bug whose only symptom is a stray write
/// through a freed pointer runs CLEAN here, and needs an E2E test instead.
/// B-2026-08-26-12 was one — an extra refcount dec through a freed box takes
/// the count to `-1` rather than to a second `free`, so the whole
/// ~1200-fixture suite passed a program that aborts in `malloc` when shipped.
pub fn link_executable_with_sanitizer(
    obj_path: &str,
    exe_path: &str,
    sanitizer_flags: &[&str],
) -> Result<(), String> {
    link_executable_impl(obj_path, exe_path, sanitizer_flags)
}

pub(crate) fn link_executable_impl(
    obj_path: &str,
    exe_path: &str,
    extra_cc_args: &[&str],
) -> Result<(), String> {
    if let Some(triple) = crate::target::cross_triple() {
        return link_executable_cross(obj_path, exe_path, triple, extra_cc_args);
    }
    // Binary-size phase 4 (Part B): pick the lean, rustls-free runtime
    // archive (`libkarac_runtime_min.a`) for programs that reference none
    // of the TLS-only runtime symbols. The lean archive omits the
    // rustls/ring dependency tree, whose unwinding/backtrace-symbolizer
    // machinery would otherwise survive `-dead_strip` onto the compute
    // path (~65 KiB on every binary — see phase-7-codegen.md § "Phase 4").
    // Detection reads the just-emitted object's referenced symbols
    // directly (ground truth), so it stays decoupled from codegen
    // internals. Any uncertainty falls back to the full archive, which is
    // always correct.
    // GPU dispatch (spike slice-0): a program that calls `gpu.dispatch`
    // references `karac_runtime_gpu_*`, which lives only in the wgpu-backed
    // `libkarac_runtime_gpu.a`. Auto-select that archive (a superset of the
    // full archive) so `gpu.dispatch` links without a manual `KARAC_RUNTIME`;
    // a non-GPU program never sees it. Computed once — also gates the macOS
    // Metal-framework flags below.
    let nm = nm_listing(obj_path);
    let nm = nm.as_deref();
    let references_gpu = object_references_gpu(nm);
    let special = native_special_archive(nm, extra_cc_args.contains(&"-fsanitize=thread"));
    let prefer_min = special == SpecialArchive::None && !object_references_tls(nm);
    let runtime_path = resolve_runtime_path(prefer_min, special)?;

    // Windows uses a separate link path (MSVC toolchain): a `clang` driver
    // (not `cc`), the Windows system import libs the runtime archive
    // references, `/OPT:REF` instead of `-dead_strip`/`--gc-sections`, and no
    // `strip` pass (Windows has no drop-in equivalent — `link_executable_impl`'s
    // strip is already `cfg!(unix)`-gated). See `link_executable_windows`.
    #[cfg(windows)]
    return link_executable_windows(obj_path, exe_path, &runtime_path, extra_cc_args);
    #[cfg(not(windows))]
    {
        let mut cmd = std::process::Command::new("cc");
        for arg in extra_cc_args {
            cmd.arg(arg);
        }
        cmd.args([
            obj_path,
            &runtime_path,
            "-o",
            exe_path,
            "-lm",
            "-lpthread",
            "-ldl",
        ]);
        // GPU dispatch (spike slice-0c): a program that calls `gpu.dispatch`
        // references `karac_runtime_gpu_*`, whose wgpu Metal backend needs the
        // macOS system frameworks (+ the objc runtime) the default compute link
        // line omits. Add them ONLY when the symbol is referenced so every
        // non-GPU binary links exactly as before. macOS-only: the native GPU
        // dogfood target is Metal (slice-0 is native-only; the Linux/Vulkan and
        // wasm/WebGPU link stories are later increments).
        if cfg!(target_os = "macos") && references_gpu {
            for framework in ["Metal", "Foundation", "QuartzCore", "CoreGraphics"] {
                cmd.args(["-framework", framework]);
            }
            cmd.arg("-lobjc");
        }
        // External native libraries from `kara.toml`'s `[link]` table
        // (`docs/spikes/self-hosting-llvm-c-ffi.md` § Linking). Search paths
        // (`-L`) precede the `-l` flags so the linker can resolve each lib
        // against them, and both follow the karac-emitted object on the line so
        // the object's undefined symbols pull from these libraries. The
        // motivating consumer is the self-hosted codegen leg linking
        // `libLLVM-18`; absent a `[link]` table this loop is empty and the line
        // is byte-identical to before.
        if let Some(link) = crate::target::native_link_config() {
            for dir in &link.search_paths {
                cmd.arg(format!("-L{dir}"));
            }
            for lib in &link.libs {
                cmd.arg(format!("-l{lib}"));
            }
        }
        // Binary-size phase 2: cross-archive DCE. The runtime exports HTTP /
        // JSON / par / map / etc. entry points unconditionally as `#[no_mangle]`,
        // and any program statically links the full archive even if it never
        // calls those subsystems. `-Wl,-dead_strip` (Mach-O) / `-Wl,--gc-sections`
        // (ELF) makes the linker compute reachability from the entry point and
        // drop unreached objects across the cc-line archive boundary. Combined
        // with `lto = "thin"` on the runtime crate (workspace `Cargo.toml`'s
        // `[profile.release.package.karac-runtime]`), the unused tokio / hyper /
        // serde_json subgraph collapses to zero bytes when the program imports
        // none of those stdlib modules. Skipped under sanitizer builds: ASAN's
        // interceptor table is reached via `__asan_*` symbols that aren't always
        // referenced from main, and dead-stripping the table breaks
        // instrumentation. See `runtime/SYMBOL_KEEP_LIST.md` for the keep-list
        // audit; the runtime declares no `#[used]` / `#[link_section]` /
        // `#[ctor]` / `#[dtor]` attributes, so every reachable runtime symbol
        // is anchored through a direct call from codegen-emitted IR.
        //
        // On Mach-O the export list matters too: ld64's `-dead_strip` keeps
        // everything reachable from the entry point OR an exported symbol,
        // and an executable exports every global by default, so each
        // `#[no_mangle]` runtime entry in the pulled archive member was a
        // root, and with them the panics behind them, std's panic hook and
        // its backtrace symbolizer (B-2026-10-30-37). Exporting `main`
        // alone gives ld64 the roots `--gc-sections` has on Linux, where an
        // executable exports nothing it does not have to.
        if !is_sanitizer_link(extra_cc_args) {
            if cfg!(target_os = "macos") {
                cmd.args(["-Wl,-dead_strip", MACHO_EXPORT_MAIN_ONLY]);
            } else if cfg!(target_os = "linux") {
                cmd.args(["-Wl,--gc-sections"]);
            }
        }
        // A link investigation's hook: `KARAC_LINK_ARGS` appends its
        // whitespace-separated words to the line and prints the linker's
        // stderr, so `-Wl,-why_live,<sym>` (ld64) or `-Wl,--print-gc-sections`
        // can say why something survives dead-stripping (B-2026-10-30-37).
        let link_args = std::env::var("KARAC_LINK_ARGS").unwrap_or_default();
        cmd.args(link_args.split_whitespace());
        let output = run_linker(&cmd).map_err(|e| linker_spawn_error("cc", &e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "Linker failed: {}{}",
                stderr,
                dependency_link_note(&stderr)
            ));
        }
        if !link_args.trim().is_empty() {
            eprint!("{}", String::from_utf8_lossy(&output.stderr));
        }

        // Binary-size phase 1: strip non-global symbols from the linked
        // executable. `strip -x` keeps the global symbol table intact (so the
        // `karac_*` runtime entry points the program actually calls remain
        // resolvable, and ASAN-instrumented builds keep the `__asan_*`
        // globals they need at runtime) and drops local debug symbols only.
        // Skipped when sanitizer flags are passed: ASAN's stack-trace
        // symbolication walks local symbol tables for function-name lookup,
        // and stripping them turns "leak in karac_par_run+0x42" into
        // "leak in <unknown>+0x42" — the sanitizer harness keeps the full
        // symbol table for diagnostic legibility. Unix-only at v1; Windows
        // toolchains lack a drop-in `strip` equivalent.
        //
        // `strip` failures are non-fatal — the executable already exists and
        // works; we just lose the size-reduction benefit on this specific
        // build. Print a stderr note rather than failing the codegen path so
        // hosts without `strip` (rare on macOS/Linux) keep producing
        // working binaries.
        // B-2026-07-27-4: also skipped when debug info was requested. `strip -x`
        // discards ALL non-global symbols, and codegen emits user functions with
        // INTERNAL linkage — so the strip is precisely what erased every
        // user-function symbol from AOT binaries at every `KARAC_OPT_LEVEL`,
        // leaving profilers (callgrind/perf) with one unnamed blob plus `main`
        // and no way to attribute cost to a construct. That blocked the whole
        // codegen perf-investigation class (see B-2026-07-26-2, where the #127
        // deficit could only be measured in whole-program aggregates). Same
        // reasoning as the sanitizer carve-out immediately above — a build that
        // asked for symbolic information should keep its symbol table — so it
        // reuses that gate's shape rather than inventing a new mechanism. The
        // default (gate off) path is unchanged, so the binary-size floor the
        // strip protects is untouched for ordinary builds.
        if cfg!(unix) && !is_sanitizer_link(extra_cc_args) && !debug_info_requested() {
            let strip_status = std::process::Command::new("strip")
                .args(["-x", exe_path])
                .output();
            match strip_status {
                Ok(o) if !o.status.success() => {
                    eprintln!(
                        "warning: `strip -x {exe_path}` failed: {}",
                        String::from_utf8_lossy(&o.stderr)
                    );
                }
                Err(e) => {
                    eprintln!("warning: failed to invoke `strip`: {e}");
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// The ld64 flag that makes `main` a Mach-O executable's only export, so
/// `-dead_strip` roots the image at its entry point alone (B-2026-10-30-37).
const MACHO_EXPORT_MAIN_ONLY: &str = "-Wl,-exported_symbol,_main";

/// A cross build's link (`--target=<triple>` naming a triple other than
/// the host's, B-2026-10-27-4): the object, the runtime archive built for
/// that triple, and that target's system libraries, through a linker for
/// it. The archive is `KARAC_RUNTIME`, else `<karac>/../lib/<triple>/` or
/// the workspace's `target/<triple>/release/`, where `cargo rustc
/// --target <triple>` leaves it. The linker is `KARAC_LINKER`, else the
/// target's GNU cross `gcc` when it is installed, else `clang
/// --target=<triple>`. The executable is not stripped: the host's `strip`
/// may not read the target's format.
fn link_executable_cross(
    obj_path: &str,
    exe_path: &str,
    triple: &str,
    extra_cc_args: &[&str],
) -> Result<(), String> {
    let runtime_path = resolve_cross_runtime_path(triple)?;
    let os: Vec<&str> = triple.split('-').skip(1).collect();
    if is_musl(triple) {
        return link_musl_static(obj_path, exe_path, triple, &runtime_path, extra_cc_args);
    }
    let (linker, mut cmd) = cross_linker(triple);
    for arg in extra_cc_args {
        cmd.arg(arg);
    }
    cmd.args([obj_path, &runtime_path, "-o", exe_path]);
    if os.contains(&"windows") {
        // `legacy_stdio_definitions` is MSVC's alone.
        for lib in WINDOWS_SYSTEM_LIBS
            .iter()
            .filter(|l| os.contains(&"msvc") || **l != "legacy_stdio_definitions")
        {
            cmd.arg(format!("-l{lib}"));
        }
    } else {
        cmd.args(["-lm", "-lpthread"]);
        if os.contains(&"linux") {
            cmd.arg("-ldl");
        }
    }
    if let Some(link) = crate::target::native_link_config() {
        for dir in &link.search_paths {
            cmd.arg(format!("-L{dir}"));
        }
        for lib in &link.libs {
            cmd.arg(format!("-l{lib}"));
        }
    }
    if !is_sanitizer_link(extra_cc_args) {
        if os.contains(&"darwin") {
            cmd.args(["-Wl,-dead_strip", MACHO_EXPORT_MAIN_ONLY]);
        } else if os.contains(&"msvc") {
            cmd.arg("-Wl,/OPT:REF");
        } else {
            cmd.arg("-Wl,--gc-sections");
        }
    }
    let output = cmd.output().map_err(|e| {
        format!(
            "Failed to invoke the linker `{linker}` for `{triple}`: {e}. Install a linker for \
             the target, or name one with KARAC_LINKER"
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "Linker `{linker}` failed for `{triple}`: {stderr}(a cross link needs the target's \
             C library and system libraries; KARAC_LINKER names another linker)"
        ));
    }
    Ok(())
}

fn is_musl(triple: &str) -> bool {
    triple.split('-').any(|c| c.starts_with("musl"))
}

fn on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
}

/// A `*-linux-musl` build links a fully static musl binary (design.md § 16;
/// B-2026-11-15-51): through `KARAC_LINKER`, a musl gcc on PATH
/// (`<arch>-linux-musl-gcc`, or `musl-gcc` for the host's arch), or clang
/// over the musl that `rustup target add <triple>` installs (its
/// `self-contained` crt objects and `libc.a`). With none of them it is
/// refused with the recipe. It linked through `clang --target`, against the
/// host's glibc, into a binary with musl's interpreter and glibc's libraries
/// that printed "Built" and could not run; a link that still comes out
/// dynamic is removed and refused.
fn link_musl_static(
    obj_path: &str,
    exe_path: &str,
    triple: &str,
    runtime_path: &str,
    extra_cc_args: &[&str],
) -> Result<(), String> {
    let arch = triple.split('-').next().unwrap_or("");
    let host_arch = std::env::consts::ARCH;
    let gcc = [format!("{arch}-linux-musl-gcc"), "musl-gcc".to_string()]
        .into_iter()
        .find(|g| on_path(g) && (g != "musl-gcc" || arch == host_arch));
    let (linker, mut cmd) = if let Ok(l) = std::env::var("KARAC_LINKER") {
        let mut cmd = std::process::Command::new(&l);
        cmd.args(["-static", obj_path, runtime_path]);
        (l, cmd)
    } else if let Some(g) = gcc {
        let mut cmd = std::process::Command::new(&g);
        cmd.args(["-static", obj_path, runtime_path]);
        (g, cmd)
    } else if let Some(dir) = musl_self_contained_dir(triple) {
        let mut cmd = std::process::Command::new("clang");
        cmd.arg(format!("--target={triple}"));
        if arch != host_arch {
            cmd.arg("-fuse-ld=lld");
        }
        cmd.args(["-static", "-nostdlib", "-nostartfiles"]);
        let o = |n: &str| dir.join(n).to_string_lossy().into_owned();
        cmd.args([o("crt1.o"), o("crti.o"), o("crtbegin.o")]);
        cmd.args([obj_path, runtime_path, "-Wl,--start-group"]);
        cmd.args([o("libunwind.a"), o("libc.a"), "-Wl,--end-group".to_string()]);
        cmd.args([o("crtend.o"), o("crtn.o")]);
        (
            format!("clang --target={triple} (musl from {})", dir.display()),
            cmd,
        )
    } else {
        return Err(format!(
            "a build for `{triple}` links a fully static musl binary and needs musl's C \
             library, which was not found. Install musl-gcc (`apt install musl-tools`) or an \
             `{arch}-linux-musl-gcc` cross toolchain, or run `rustup target add {triple}`, \
             whose musl karac links with clang; KARAC_LINKER names another linker"
        ));
    };
    for arg in extra_cc_args {
        cmd.arg(arg);
    }
    cmd.args(["-o", exe_path]);
    if let Some(link) = crate::target::native_link_config() {
        for dir in &link.search_paths {
            cmd.arg(format!("-L{dir}"));
        }
        for lib in &link.libs {
            cmd.arg(format!("-l{lib}"));
        }
    }
    if !is_sanitizer_link(extra_cc_args) {
        cmd.arg("-Wl,--gc-sections");
    }
    let output = cmd.output().map_err(|e| {
        format!(
            "Failed to invoke the linker `{linker}` for `{triple}`: {e}. Install a linker for \
             the target, or name one with KARAC_LINKER"
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "Linker `{linker}` failed for `{triple}`: {stderr}(a musl link needs musl's C \
             library; KARAC_LINKER names another linker)"
        ));
    }
    if elf_has_interpreter(std::path::Path::new(exe_path)) {
        let _ = std::fs::remove_file(exe_path);
        return Err(format!(
            "the linker `{linker}` made a dynamically linked binary for `{triple}`, which must \
             be fully static; it was removed. Link with a musl toolchain (musl-gcc, or \
             `rustup target add {triple}`), or a KARAC_LINKER that links statically"
        ));
    }
    Ok(())
}

/// The musl crt objects and `libc.a` a Rust toolchain ships for `triple`:
/// beside karac in a release bundle, or under the active or the build
/// toolchain's `lib/rustlib/<triple>/lib/self-contained`.
fn musl_self_contained_dir(triple: &str) -> Option<std::path::PathBuf> {
    let has_libc = |d: &std::path::Path| d.join("crt1.o").is_file() && d.join("libc.a").is_file();
    let mut dirs = Vec::new();
    if let Some(bin) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.to_path_buf()))
    {
        dirs.push(bin.join("../lib").join(triple).join("self-contained"));
    }
    if let Ok(libdir) = rustc_print(&["--print", "target-libdir", "--target", triple]) {
        dirs.push(std::path::Path::new(libdir.trim()).join("self-contained"));
    }
    if let Some((sysroot, _)) = build_rust_toolchain() {
        dirs.push(
            sysroot
                .join("lib/rustlib")
                .join(triple)
                .join("lib/self-contained"),
        );
    }
    dirs.into_iter().find(|d| has_libc(d))
}

/// Whether the ELF file at `path` names a program interpreter (`PT_INTERP`):
/// a dynamically linked executable. False for a file that is not a 64-bit
/// little-endian ELF, which is not this check's to judge.
fn elf_has_interpreter(path: &std::path::Path) -> bool {
    let Ok(b) = std::fs::read(path) else {
        return false;
    };
    if b.len() < 64 || &b[..4] != b"\x7fELF" || b[4] != 2 || b[5] != 1 {
        return false;
    }
    let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as usize;
    let phoff = u64::from_le_bytes(b[32..40].try_into().unwrap()) as usize;
    let (phentsize, phnum) = (u16_at(54), u16_at(56));
    (0..phnum).any(|i| {
        let o = phoff + i * phentsize;
        o + 4 <= b.len() && u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) == 3
    })
}

/// The linker a cross build for `triple` runs, with its name.
fn cross_linker(triple: &str) -> (String, std::process::Command) {
    if let Ok(l) = std::env::var("KARAC_LINKER") {
        return (l.clone(), std::process::Command::new(l));
    }
    let arch = triple.split('-').next().unwrap_or("");
    // The GNU toolchains' names for the Rust triples.
    let gnu = if triple.ends_with("-windows-gnu") {
        Some(format!("{arch}-w64-mingw32-gcc"))
    } else if triple.ends_with("-linux-gnu") {
        Some(format!("{arch}-linux-gnu-gcc"))
    } else {
        None
    };
    let on_path = |name: &str| {
        std::env::var_os("PATH")
            .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
    };
    match gnu.filter(|g| on_path(g)) {
        Some(g) => (g.clone(), std::process::Command::new(g)),
        None => {
            let mut cmd = std::process::Command::new("clang");
            cmd.arg(format!("--target={triple}"));
            (format!("clang --target={triple}"), cmd)
        }
    }
}

/// The runtime archive a cross build for `triple` links.
fn resolve_cross_runtime_path(triple: &str) -> Result<String, String> {
    if let Ok(p) = std::env::var("KARAC_RUNTIME") {
        return if std::path::Path::new(&p).exists() {
            Ok(p)
        } else {
            Err(format!("KARAC_RUNTIME set to {p} but file does not exist"))
        };
    }
    let mut dirs = Vec::new();
    if let Some(bin) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.to_path_buf()))
    {
        dirs.push(bin.join("../lib").join(triple));
    }
    dirs.push(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(triple)
            .join("release"),
    );
    for d in &dirs {
        for n in ["libkarac_runtime.a", "karac_runtime.lib"] {
            let p = d.join(n);
            if p.exists() {
                return Ok(p.to_string_lossy().into_owned());
            }
        }
    }
    Err(format!(
        "a build for `{triple}` needs the runtime archive built for it — not found. Build it \
         with `rustup target add {triple}` and `cargo rustc -p karac-runtime --release --target \
         {triple} --crate-type staticlib` in the karac workspace (it lands in \
         target/{triple}/release/), or set KARAC_RUNTIME to its path"
    ))
}

// ── Producer-mode library artifacts (additive-interop Slice 2) ──────
//
// The dual of `link_executable_impl`: instead of linking the emitted
// object into an executable, package it — with the runtime archive
// bundled in — as a C-ABI library the emitted `pub extern "C" fn`
// surface is callable through. See design.md § Exported C ABI and
// spikes/additive-interop-adoption.md Slice 2.

/// Kind of native library artifact a `--crate-type staticlib/cdylib`
/// build emits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeLibKind {
    /// `.a` static archive. Thick — the resolved runtime archive is
    /// merged in, so the consumer links with no karac toolchain present
    /// (`-l<name>` alone pulls the runtime symbols the exports reference).
    StaticLib,
    /// `.so` (Linux) / `.dylib` (macOS) shared library. The runtime is
    /// statically pulled in and dead-stripped to what the exports use;
    /// on macOS the install-name is `@rpath`-based so the consumer
    /// resolves it by rpath rather than an absolute build-machine path.
    CDylib,
}

impl NativeLibKind {
    /// Filename extension for this artifact kind on the host platform,
    /// including the leading dot. Static archives are `.a` everywhere;
    /// a shared library is `.dylib` on macOS and `.so` elsewhere.
    pub fn artifact_extension(&self) -> &'static str {
        match self {
            NativeLibKind::StaticLib => {
                if cfg!(windows) {
                    // MSVC static import/object archive.
                    ".lib"
                } else {
                    ".a"
                }
            }
            NativeLibKind::CDylib => {
                if cfg!(target_os = "macos") {
                    ".dylib"
                } else if cfg!(windows) {
                    ".dll"
                } else {
                    ".so"
                }
            }
        }
    }
}

/// Package the emitted object into a native C-ABI library artifact at
/// `out_path`. `lib_name` is the bare library stem (no `lib` prefix, no
/// extension) — used for the macOS `-install_name`. The runtime archive
/// is resolved with the same lean-vs-full logic as the executable path
/// (`resolve_runtime_path`, keyed on whether the object references any
/// TLS-only symbol) and bundled into the artifact so it is not left
/// dangling a `libkarac_runtime` dependency on the consumer's link line.
pub fn link_native_library(
    obj_path: &str,
    out_path: &str,
    kind: NativeLibKind,
    lib_name: &str,
    export_symbols: &[String],
) -> Result<(), String> {
    let nm = nm_listing(obj_path);
    let nm = nm.as_deref();
    let references_gpu = object_references_gpu(nm);
    let special = native_special_archive(nm, false);
    let prefer_min = special == SpecialArchive::None && !object_references_tls(nm);
    let runtime_path = resolve_runtime_path(prefer_min, special)?;
    match kind {
        NativeLibKind::StaticLib => link_static_library(obj_path, out_path, &runtime_path),
        NativeLibKind::CDylib => link_shared_library(
            obj_path,
            out_path,
            &runtime_path,
            lib_name,
            references_gpu,
            export_symbols,
        ),
    }
}

/// Build a thick `.a`: the emitted object plus every member of the
/// runtime archive, so the consumer needs only `-l<name>` (the runtime
/// symbols the exports reference come along). macOS has `libtool
/// -static` for exactly this; on Linux/BSD an `ar -M` MRI script does
/// the archive merge (`ar` cannot merge archives on the command line —
/// `addlib` in a script is the portable way). The output is removed
/// first so a stale archive from a prior build is never appended to.
fn link_static_library(obj_path: &str, out_path: &str, runtime_path: &str) -> Result<(), String> {
    let _ = std::fs::remove_file(out_path);
    #[cfg(windows)]
    {
        // MSVC `.lib` merge. `llvm-ar` speaks the GNU `ar -M` MRI script
        // (the `addlib` archive-merge verb `lib.exe` lacks), so the thick
        // archive is built with the same script as the unix path — the
        // consumer then links `<name>.lib` alone and the referenced runtime
        // members come along. `llvm-ar` ships with the LLVM/clang toolchain
        // this producer path already requires for the DLL link. No `ranlib`
        // step: `llvm-ar` writes the archive symbol index on `save`.
        use std::io::Write;
        let script =
            format!("create {out_path}\naddmod {obj_path}\naddlib {runtime_path}\nsave\nend\n");
        let mut child = std::process::Command::new("llvm-ar")
            .arg("-M")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| {
                format!(
                    "Failed to invoke llvm-ar: {e}. Install LLVM/clang and ensure it is on PATH."
                )
            })?;
        child
            .stdin
            .take()
            .ok_or_else(|| "llvm-ar: failed to open stdin".to_string())?
            .write_all(script.as_bytes())
            .map_err(|e| format!("llvm-ar: failed to write MRI script: {e}"))?;
        let output = child
            .wait_with_output()
            .map_err(|e| format!("llvm-ar: failed to wait: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "llvm-ar failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        return Ok(());
    }
    #[cfg(not(windows))]
    {
        link_static_library_unix(obj_path, out_path, runtime_path)
    }
}

/// Unix (`libtool -static` on macOS / `ar -M` MRI on Linux/BSD) thick-archive
/// merge. Split out so the Windows arm can no-op the unix body without a
/// dead-code lint on the `libtool`/`ar` paths.
#[cfg(not(windows))]
fn link_static_library_unix(
    obj_path: &str,
    out_path: &str,
    runtime_path: &str,
) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        let output = std::process::Command::new("libtool")
            .args(["-static", "-o", out_path, obj_path, runtime_path])
            .output()
            .map_err(|e| format!("Failed to invoke libtool: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "libtool failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        return Ok(());
    }
    // Linux / other unix: `ar -M` reads an MRI script from stdin.
    use std::io::Write;
    let script =
        format!("create {out_path}\naddmod {obj_path}\naddlib {runtime_path}\nsave\nend\n");
    let mut child = std::process::Command::new("ar")
        .arg("-M")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to invoke ar: {e}"))?;
    child
        .stdin
        .take()
        .ok_or_else(|| "ar: failed to open stdin".to_string())?
        .write_all(script.as_bytes())
        .map_err(|e| format!("ar: failed to write MRI script: {e}"))?;
    let output = child
        .wait_with_output()
        .map_err(|e| format!("ar: failed to wait: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "ar failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    // Index the merged archive so a consumer's linker resolves members in
    // any order (`addlib` preserves members but the MRI `save` does not
    // always regenerate the symbol table on every `ar` build).
    let ranlib = std::process::Command::new("ranlib").arg(out_path).output();
    if let Ok(o) = ranlib {
        if !o.status.success() {
            eprintln!(
                "warning: `ranlib {out_path}` failed: {}",
                String::from_utf8_lossy(&o.stderr)
            );
        }
    }
    Ok(())
}

/// Link a `.so`/`.dylib`: `cc -shared` (Linux) / `cc -dynamiclib`
/// (macOS) over the emitted object + the runtime archive, dead-stripping
/// the runtime subgraph the exports don't reach (the exported
/// `pub extern "C"` symbols are default-visibility, so they survive as
/// GC roots and stay in the dynamic symbol table). On macOS the
/// install-name is `@rpath/lib<name>.dylib` so the consumer resolves the
/// library by rpath, not the absolute build-machine path (the
/// producer-mode dylib gotcha).
fn link_shared_library(
    obj_path: &str,
    out_path: &str,
    runtime_path: &str,
    lib_name: &str,
    references_gpu: bool,
    export_symbols: &[String],
) -> Result<(), String> {
    #[cfg(windows)]
    {
        let _ = references_gpu; // no Metal/GPU link story on Windows yet.
        return link_shared_library_windows(
            obj_path,
            out_path,
            lib_name,
            runtime_path,
            export_symbols,
        );
    }
    #[cfg(not(windows))]
    {
        let _ = export_symbols; // unix `.so`/`.dylib` export every default-visibility symbol.
        link_shared_library_unix(obj_path, out_path, runtime_path, lib_name, references_gpu)
    }
}

/// Unix (`cc -shared` / `-dynamiclib`) shared-object link. See
/// [`link_shared_library`] for the runtime-lifecycle-root and macOS
/// install-name rationale.
#[cfg(not(windows))]
fn link_shared_library_unix(
    obj_path: &str,
    out_path: &str,
    runtime_path: &str,
    lib_name: &str,
    references_gpu: bool,
) -> Result<(), String> {
    let mut cmd = std::process::Command::new("cc");
    if cfg!(target_os = "macos") {
        cmd.arg("-dynamiclib");
    } else {
        cmd.arg("-shared");
    }
    cmd.args([
        obj_path,
        runtime_path,
        "-o",
        out_path,
        "-lm",
        "-lpthread",
        "-ldl",
    ]);
    // The runtime lifecycle entry points (`karac_runtime_init` /
    // `_shutdown`) live in the runtime archive and are NOT referenced by
    // the emitted object (a kernel doesn't call them — the C host does),
    // so `--gc-sections` would neither pull them from the archive nor
    // export them. The C header always declares them, so force them in as
    // undefined roots. GNU ld spells the flag `-u <name>`; ld64 (macOS)
    // uses the underscore-prefixed C symbol.
    for sym in ["karac_runtime_init", "karac_runtime_shutdown"] {
        if cfg!(target_os = "macos") {
            cmd.arg(format!("-Wl,-u,_{sym}"));
        } else {
            cmd.arg(format!("-Wl,-u,{sym}"));
        }
    }
    if cfg!(target_os = "macos") {
        cmd.args(["-install_name", &format!("@rpath/lib{lib_name}.dylib")]);
        if references_gpu {
            for framework in ["Metal", "Foundation", "QuartzCore", "CoreGraphics"] {
                cmd.args(["-framework", framework]);
            }
            cmd.arg("-lobjc");
        }
    }
    if let Some(link) = crate::target::native_link_config() {
        for dir in &link.search_paths {
            cmd.arg(format!("-L{dir}"));
        }
        for lib in &link.libs {
            cmd.arg(format!("-l{lib}"));
        }
    }
    if cfg!(target_os = "macos") {
        cmd.arg("-Wl,-dead_strip");
    } else if cfg!(target_os = "linux") {
        cmd.arg("-Wl,--gc-sections");
    }
    let output = run_linker(&cmd).map_err(|e| linker_spawn_error("cc", &e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "Linker failed: {}{}",
            stderr,
            dependency_link_note(&stderr)
        ));
    }
    Ok(())
}

/// Run a linker command, retrying only when the linker itself dies by
/// signal (GNU ld signal 7 / bus error under disk pressure in parallel
/// CI linking). Real link errors (undefined symbols etc.) fail at once.
fn run_linker(cmd: &std::process::Command) -> std::io::Result<std::process::Output> {
    let mut last = None;
    for attempt in 0..3 {
        let mut c = std::process::Command::new(cmd.get_program());
        c.args(cmd.get_args());
        for (k, v) in cmd.get_envs() {
            match v {
                Some(v) => {
                    c.env(k, v);
                }
                None => {
                    c.env_remove(k);
                }
            }
        }
        if let Some(d) = cmd.get_current_dir() {
            c.current_dir(d);
        }
        let out = c.output()?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        let linker_crashed = stderr.contains("ld terminated with signal")
            || stderr.contains("Bus error")
            || stderr.contains("collect2: fatal error");
        if out.status.success() || !linker_crashed {
            return Ok(out);
        }
        last = Some(out);
        if attempt < 2 {
            std::thread::sleep(std::time::Duration::from_secs(2 << attempt));
        }
    }
    Ok(last.unwrap())
}

/// The error for a linker `program` that could not be started: when it
/// is not on PATH, what to install, as a newcomer meets it at their first
/// `karac build` (B-2026-11-07-50).
fn linker_spawn_error(program: &str, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!(
            "karac build needs a C linker: could not run `{program}` (not found on PATH). \
             Install build-essential (Debian/Ubuntu) or the Xcode command-line tools \
             (macOS); `karac run` works without one."
        )
    } else {
        format!("could not run the linker `{program}`: {e}")
    }
}

/// System import libs the runtime archive references (from
/// `cargo rustc -p karac-runtime --crate-type staticlib --print
/// native-static-libs`): ws2_32 (sockets), bcrypt + advapi32 (ring / RNG),
/// userenv, ntdll, dbghelp (backtrace), kernel32, winmm (high-res timer),
/// legacy_stdio_definitions (the UCRT `printf` shim codegen references). Shared
/// by the executable and shared-library Windows link paths; `clang` passes each
/// to the linker as `<name>.lib`. A cross build for Windows links them too.
const WINDOWS_SYSTEM_LIBS: &[&str] = &[
    "ws2_32",
    "bcrypt",
    "advapi32",
    "userenv",
    "ntdll",
    "dbghelp",
    "kernel32",
    "winmm",
    "legacy_stdio_definitions",
];

/// Windows (MSVC) shared-library (`.dll`) link — the producer-mode analog of
/// [`link_executable_windows`]. Uses `clang` as the linker driver (drives
/// `lld-link`/`link.exe`, links the MSVC CRT, resolves the runtime archive's
/// system-lib references) with `-shared`, and — the Windows-specific part —
/// names every exported symbol on the link line.
///
/// Unix shared objects export every default-visibility symbol automatically,
/// so the `.so`/`.dylib` path needs no export list. A Windows DLL is the
/// opposite: it exports **nothing** unless each symbol is named
/// (`link.exe`/`lld-link` have no "export all" for C symbols the way `ld`
/// does), so each entry in `export_symbols` — the `pub extern "C" fn` names,
/// their `karac_free_<name>` destructors, and the two runtime lifecycle
/// entry points — is passed as `-Wl,/EXPORT:<name>`. `/EXPORT` doubles as the
/// GC root the unix path gets from default visibility, so the referenced
/// runtime subgraph survives `/OPT:REF` and the unreferenced rest is stripped.
/// `/IMPLIB:<stem>.lib` emits the companion import library the consumer links
/// against (the Windows analog of linking `-l<name>` for the `.so`).
#[cfg(windows)]
fn link_shared_library_windows(
    obj_path: &str,
    out_path: &str,
    lib_name: &str,
    runtime_path: &str,
    export_symbols: &[String],
) -> Result<(), String> {
    let mut cmd = std::process::Command::new("clang");
    cmd.arg("-shared");
    cmd.args([obj_path, runtime_path, "-o", out_path]);
    for lib in WINDOWS_SYSTEM_LIBS {
        cmd.arg(format!("-l{lib}"));
    }
    // Name every exported symbol: a DLL publishes nothing implicitly.
    for sym in export_symbols {
        cmd.arg(format!("-Wl,/EXPORT:{sym}"));
    }
    // Companion import library next to the DLL, `<stem>.lib` — the artifact a
    // consumer links against to bind the DLL's exports at load time.
    let implib = std::path::Path::new(out_path)
        .with_file_name(format!("{lib_name}.lib"))
        .to_string_lossy()
        .into_owned();
    cmd.arg(format!("-Wl,/IMPLIB:{implib}"));
    if let Some(link) = crate::target::native_link_config() {
        for dir in &link.search_paths {
            cmd.arg(format!("-L{dir}"));
        }
        for lib in &link.libs {
            cmd.arg(format!("-l{lib}"));
        }
    }
    // Dead-strip the unreferenced runtime subgraph (the `-dead_strip` /
    // `--gc-sections` analog); the `/EXPORT`ed symbols are the GC roots.
    cmd.arg("-Wl,/OPT:REF");
    let output = cmd.output().map_err(|e| {
        format!(
            "Failed to invoke linker (clang): {e}. Install LLVM/clang and ensure it is on PATH."
        )
    })?;
    if !output.status.success() {
        return Err(format!(
            "Linker (clang) failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(())
}

/// Windows (MSVC) link path — the analog of the unix `cc` body in
/// [`link_executable_impl`]. Uses `clang` as the linker driver (it auto-detects
/// the installed VS toolchain, links the MSVC CRT, and resolves the
/// `mainCRTStartup → main` entry the codegen-emitted object provides), passes
/// the Windows system import libs the runtime archive (tokio / mio / ring /
/// backtrace) references — obtained from `cargo rustc … --print
/// native-static-libs` — and dead-strips with `/OPT:REF` (the linker computes
/// reachability from the entry, dropping the unreferenced runtime subgraph the
/// unix path drops via `-dead_strip` / `--gc-sections`). No `strip` pass:
/// Windows has no drop-in equivalent (the unix path's strip is already
/// `cfg!(unix)`-gated).
///
/// `clang` drives `lld-link` (or `link.exe`), which honors the `raw-dylib`
/// import directives `windows-sys` embeds in the runtime object files, so the
/// `windows.0.52.0` import library does not need to be named explicitly.
#[cfg(windows)]
fn link_executable_windows(
    obj_path: &str,
    exe_path: &str,
    runtime_path: &str,
    extra_cc_args: &[&str],
) -> Result<(), String> {
    let mut cmd = std::process::Command::new("clang");
    for arg in extra_cc_args {
        cmd.arg(arg);
    }
    cmd.args([obj_path, runtime_path, "-o", exe_path]);
    for lib in WINDOWS_SYSTEM_LIBS {
        cmd.arg(format!("-l{lib}"));
    }
    // External native libraries from `kara.toml`'s `[link]` table (parallels
    // the unix path's `native_link_config` loop).
    if let Some(link) = crate::target::native_link_config() {
        for dir in &link.search_paths {
            cmd.arg(format!("-L{dir}"));
        }
        for lib in &link.libs {
            cmd.arg(format!("-l{lib}"));
        }
    }
    // Dead-strip equivalent: `/OPT:REF` drops unreferenced sections (the
    // unix `-dead_strip` / `--gc-sections` analog). Skipped under a sanitizer
    // build, matching the unix path.
    if !is_sanitizer_link(extra_cc_args) {
        cmd.args(["-Wl,/OPT:REF"]);
    }

    let output = cmd.output().map_err(|e| {
        format!(
            "Failed to invoke linker (clang): {e}. Install LLVM/clang and ensure it is on PATH."
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Linker (clang) failed: {stderr}"));
    }
    Ok(())
}

/// True when this build asked for debug information (`KARAC_DEBUG_INFO`, the
/// same gate `di_init` reads). Such a build must keep its symbol table: `strip
/// -x` discards every non-global symbol, and codegen gives user functions
/// INTERNAL linkage, so stripping erases exactly the names a debugger or
/// profiler needs (B-2026-07-27-4). Read here rather than threaded through the
/// link signature so the check sits next to the strip it guards and matches the
/// sanitizer carve-out's shape; the gate is process-global and read once per
/// link, so there is no cost on the default path.
fn debug_info_requested() -> bool {
    matches!(std::env::var("KARAC_DEBUG_INFO"), Ok(v) if v != "0")
}

/// True if any extra cc flag enables a sanitizer instrumentation runtime.
/// Sanitizer runtimes rely on local symbol tables for stack-trace
/// symbolication, so stripped sanitizer binaries print
/// `<unknown>+0xN` frames in their reports — keep symbols on those
/// builds.
pub(crate) fn is_sanitizer_link(extra_cc_args: &[&str]) -> bool {
    extra_cc_args.iter().any(|a| a.starts_with("-fsanitize"))
}

/// Runtime symbols that exist ONLY in the full (`tls`-feature) archive.
/// If a program's emitted object references any of these, it must link
/// the full `libkarac_runtime.a`; otherwise the lean
/// `libkarac_runtime_min.a` (rustls-free, ~65 KiB lighter on the linked
/// binary — see phase-7-codegen.md § "Phase 4") is sufficient and
/// preferred. Matched as substrings of `nm` symbol names (Mach-O prefixes
/// each with `_`, so substring matching is prefix-agnostic). NOTE the
/// `_https` discriminator: plain `karac_runtime_serve_http` /
/// `_serve_http_static` and the server-side `_http_request_*` /
/// `_http_response_*` getters stay in BOTH archives and must NOT match.
const TLS_RUNTIME_SYMBOL_MARKERS: &[&str] = &[
    "karac_runtime_tls_",
    "karac_runtime_serve_https",
    "karac_runtime_serve_ws_tls",
    "karac_runtime_http_client_",
    "karac_runtime_http_builder_",
    "karac_runtime_ws_accept_tls",
    // `std.crypto` (runtime/src/mir_crypto.rs) is `ring`, which `tls` brings.
    "karac_crypto_",
    // The TLS server (`runtime/src/mir_tls.rs`), `ready_tls` included.
    "karac_mir_tls",
    "karac_mir_ready_tls",
    // A client call's readiness in a task (`runtime/src/mir_http.rs`).
    "karac_mir_ready_http",
];

/// Scan the object's symbol listing ([`nm_listing`]) for any reference to a
/// TLS-only runtime symbol. A Kāra-emitted object never *defines*
/// `karac_runtime_*` (those live in the archive), so any appearance is a
/// reference. Conservative on failure: if the object cannot be read, or
/// `KARAC_FORCE_FULL_RUNTIME` is set, returns `true` so the caller links
/// the full archive (always correct, just larger).
fn object_references_tls(nm: Option<&str>) -> bool {
    if std::env::var_os("KARAC_FORCE_FULL_RUNTIME").is_some() {
        return true;
    }
    // Unreadable: can't prove the program is TLS-free, so be safe.
    nm.is_none_or(symbol_listing_references_tls)
}

/// The emitted object's symbols, one name a line as `nm` lists them, or
/// `None` when the object cannot be read. Read once per link, in process:
/// the archive choice asks it up to five questions, and an `nm` run for
/// each cost about 25 ms of every build.
fn nm_listing(obj_path: &str) -> Option<String> {
    let buf =
        inkwell::memory_buffer::MemoryBuffer::create_from_file(std::path::Path::new(obj_path))
            .ok()?;
    let object = buf.create_binary_file(None).ok()?;
    let mut symbols = object.get_symbols()?;
    let mut out = String::new();
    while let Some(symbol) = symbols.next_symbol() {
        if let Some(name) = symbol.get_name() {
            out.push_str(&name.to_string_lossy());
            out.push('\n');
        }
    }
    Some(out)
}

/// Scan the object's symbol listing for a reference to a `karac_runtime_gpu_*` symbol — i.e.
/// the program calls `gpu.dispatch` (spike slice-0c). Such a binary links the
/// wgpu-backed GPU runtime archive, whose Metal backend pulls in macOS system
/// frameworks the default compute link line omits; the caller adds them only
/// when this is true so non-GPU binaries are byte-for-byte unaffected.
/// Conservative on an unreadable object: `false` (no GPU frameworks) — a genuinely
/// GPU-using program then fails at link with a clear missing-symbol error
/// rather than silently mislinking.
fn object_references_gpu(nm: Option<&str>) -> bool {
    nm.is_some_and(symbol_listing_references_gpu)
}

/// Pure predicate over `nm`-style symbol-listing text: true iff any line names
/// a `karac_runtime_gpu_*` symbol. Split from the `nm` shell-out so it is
/// unit-testable without an object file (twin of
/// [`symbol_listing_references_tls`]).
fn symbol_listing_references_gpu(nm_output: &str) -> bool {
    nm_output
        .lines()
        .any(|line| line.contains("karac_runtime_gpu_"))
}

/// Whether the emitted object references a `karac_regex_*` symbol — i.e. the
/// program uses `Regex.compile` / `is_match`. Those symbols live only in the
/// opt-in `libkarac_runtime_regex.a`, so a hit selects that archive
/// (B-2026-07-14-19). Mirrors `object_references_gpu`.
fn object_references_regex(nm: Option<&str>) -> bool {
    nm.is_some_and(symbol_listing_references_regex)
}

fn symbol_listing_references_regex(nm_output: &str) -> bool {
    nm_output.lines().any(|line| line.contains("karac_regex_"))
}

/// Whether the emitted object references a `karac_arrow_*` symbol — i.e. the
/// program serializes Arrow IPC (`to_arrow_ipc`). Those symbols live only in
/// the opt-in `libkarac_runtime_arrow.a`, so a hit selects that archive.
/// Mirrors `object_references_regex`.
fn object_references_arrow(nm: Option<&str>) -> bool {
    nm.is_some_and(symbol_listing_references_arrow)
}

fn symbol_listing_references_arrow(nm_output: &str) -> bool {
    nm_output.lines().any(|line| line.contains("karac_arrow_"))
}

/// Whether the emitted object references a `karac_unicode_*` symbol — i.e. the
/// program calls `String.normalize(form)`. Those symbols live only in the
/// opt-in `libkarac_runtime_unicode.a`, so a hit selects that archive
/// (B-2026-08-20-41). Mirrors `object_references_regex`.
fn object_references_unicode(nm: Option<&str>) -> bool {
    nm.is_some_and(symbol_listing_references_unicode)
}

fn symbol_listing_references_unicode(nm_output: &str) -> bool {
    nm_output
        .lines()
        .any(|line| line.contains("karac_unicode_"))
}

/// Pure predicate over `nm`-style symbol-listing text: true iff any line
/// names a TLS-only runtime symbol. Split out from the `nm` shell-out so
/// the marker matching — in particular the `serve_http` vs `serve_https`
/// and `http_request`/`http_response` (server, both archives) vs
/// `http_client`/`http_builder` (client, TLS-only) discrimination — is
/// unit-testable without an object file.
fn symbol_listing_references_tls(nm_output: &str) -> bool {
    nm_output
        .lines()
        .any(|line| TLS_RUNTIME_SYMBOL_MARKERS.iter().any(|m| line.contains(m)))
}

/// Resolve the runtime archive to link. When `prefer_min` is true (the
/// program referenced no TLS-only symbol), prefer the lean
/// `libkarac_runtime_min.a` at each resolution tier, falling back to the
/// full `libkarac_runtime.a` when no lean archive is present (so a
/// distribution that ships only the full archive still links correctly).
/// Resolution order: `KARAC_RUNTIME` override → installed `<bin>/../lib`
/// → dev `target/release`.
///
/// `KARAC_RUNTIME` is honored **verbatim** — it names the exact archive
/// file to link, with no lean-sibling substitution. It's the dev/test
/// iteration hatch ("use exactly this archive I just built"), and tests
/// that link feature-gated symbols (e.g. `tests/park_and_wake.rs`'s
/// `test-helpers` build) depend on the named file being the linked file.
/// An earlier version substituted a `libkarac_runtime_min.a` sitting
/// beside the override when `prefer_min` held; that silently swapped the
/// test-helpers archive for the lean one and broke park_and_wake with an
/// undefined `_karac_runtime_test_bind_and_print_port` whenever a lean
/// archive existed on disk. The min preference now applies only to the
/// directory-search tiers (2 and 3), where no specific file was named.
/// The archive a native link of an object whose symbol listing is `nm` takes
/// (`tsan` for a `-fsanitize=thread` link). The GPU and Arrow supersets win
/// alone. A program that both matches (`karac_regex_*`) and normalizes
/// (`karac_unicode_*`) takes the archive built with both features: two
/// opt-in archives each carry the whole runtime, so linking both is
/// `multiple definition` of every runtime symbol, and a separate Rust
/// add-on archive would duplicate std's (`rust_eh_personality`), measured
/// for B-2026-12-04-16.
fn native_special_archive(nm: Option<&str>, tsan: bool) -> SpecialArchive {
    let references_gpu = object_references_gpu(nm);
    let references_arrow = !references_gpu && object_references_arrow(nm);
    let plain = !references_gpu && !references_arrow;
    let references_regex = plain && object_references_regex(nm);
    let references_unicode = plain && object_references_unicode(nm);
    // A ThreadSanitizer link takes a TSan-built archive: TSan sees the
    // order the pool's lock imposes only in instrumented code
    // (`mir_asan.rs`). One that dispatches to the GPU or writes Arrow has no
    // TSan archive and is refused naming its opt-in; no v2 backend emits
    // those symbols today, so that half is a guard (B-2026-11-15-92).
    if tsan {
        return match (
            references_gpu,
            references_arrow,
            references_regex,
            references_unicode,
        ) {
            (true, ..) => SpecialArchive::TsanWithout("`gpu.dispatch` (the GPU archive)"),
            (_, true, ..) => SpecialArchive::TsanWithout("Arrow IPC (the arrow archive)"),
            (_, _, true, true) => SpecialArchive::TsanRegexUnicode,
            (_, _, true, false) => SpecialArchive::TsanRegex,
            (_, _, false, true) => SpecialArchive::TsanUnicode,
            _ => SpecialArchive::Tsan,
        };
    }
    match (
        references_gpu,
        references_arrow,
        references_regex,
        references_unicode,
    ) {
        (true, ..) => SpecialArchive::Gpu,
        (_, true, ..) => SpecialArchive::Arrow,
        (_, _, true, true) => SpecialArchive::RegexUnicode,
        (_, _, true, false) => SpecialArchive::Regex,
        (_, _, false, true) => SpecialArchive::Unicode,
        _ => SpecialArchive::None,
    }
}

/// Which opt-in *superset* archive a program needs, if any. These are distinct
/// artifacts built from the full archive plus one heavy backend, each resolving
/// a symbol family nothing else carries — so a hit takes priority and never
/// falls back to the lean/full archives. [`native_special_archive`] picks
/// one; regex and unicode together take the archive built with both.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpecialArchive {
    /// No opt-in backend — the ordinary lean/full axis applies.
    None,
    /// `karac_runtime_gpu_*` — `libkarac_runtime_gpu.a` (wgpu backend).
    Gpu,
    /// `karac_regex_*` — `libkarac_runtime_regex.a` (the `regex` crate).
    Regex,
    /// `karac_arrow_*` — `libkarac_runtime_arrow.a` (the arrow-rs IPC crates).
    Arrow,
    /// `karac_unicode_*` — `libkarac_runtime_unicode.a` (the ICU normalization
    /// tables).
    Unicode,
    /// Both `karac_regex_*` and `karac_unicode_*` —
    /// `libkarac_runtime_regex_unicode.a`, built with both features
    /// (B-2026-12-04-16).
    RegexUnicode,
    /// A `-fsanitize=thread` link — `libkarac_runtime_tsan.a`, the full
    /// archive built with `-Zsanitizer=thread`.
    Tsan,
    /// A `-fsanitize=thread` link of a `karac_unicode_*` program —
    /// `libkarac_runtime_tsan_unicode.a`, the unicode archive built so.
    TsanUnicode,
    /// A `-fsanitize=thread` link of a `karac_regex_*` program —
    /// `libkarac_runtime_tsan_regex.a`, the regex archive built so.
    TsanRegex,
    /// A `-fsanitize=thread` link of a program that both matches and
    /// normalizes — `libkarac_runtime_tsan_regex_unicode.a`.
    TsanRegexUnicode,
    /// A `-fsanitize=thread` link of a program that needs an opt-in with no
    /// TSan build (named here): refused.
    TsanWithout(&'static str),
}

pub(crate) fn resolve_runtime_path(
    prefer_min: bool,
    special: SpecialArchive,
) -> Result<String, String> {
    // Windows (MSVC) names a `staticlib` crate `karac_runtime.lib`, not the
    // unix `libkarac_runtime.a`. The `KARAC_RUNTIME` override (tier 1) is
    // honored verbatim on either platform.
    #[cfg(windows)]
    const FULL: &str = "karac_runtime.lib";
    #[cfg(windows)]
    const MIN: &str = "karac_runtime_min.lib";
    #[cfg(windows)]
    const GPU: &str = "karac_runtime_gpu.lib";
    #[cfg(windows)]
    const REGEX: &str = "karac_runtime_regex.lib";
    #[cfg(windows)]
    const ARROW: &str = "karac_runtime_arrow.lib";
    #[cfg(windows)]
    const UNICODE: &str = "karac_runtime_unicode.lib";
    #[cfg(windows)]
    const TSAN: &str = "karac_runtime_tsan.lib";
    #[cfg(windows)]
    const TSAN_UNICODE: &str = "karac_runtime_tsan_unicode.lib";
    #[cfg(windows)]
    const TSAN_REGEX: &str = "karac_runtime_tsan_regex.lib";
    #[cfg(windows)]
    const REGEX_UNICODE: &str = "karac_runtime_regex_unicode.lib";
    #[cfg(windows)]
    const TSAN_REGEX_UNICODE: &str = "karac_runtime_tsan_regex_unicode.lib";
    #[cfg(not(windows))]
    const FULL: &str = "libkarac_runtime.a";
    #[cfg(not(windows))]
    const MIN: &str = "libkarac_runtime_min.a";
    #[cfg(not(windows))]
    const GPU: &str = "libkarac_runtime_gpu.a";
    #[cfg(not(windows))]
    const REGEX: &str = "libkarac_runtime_regex.a";
    #[cfg(not(windows))]
    const ARROW: &str = "libkarac_runtime_arrow.a";
    #[cfg(not(windows))]
    const UNICODE: &str = "libkarac_runtime_unicode.a";
    #[cfg(not(windows))]
    const TSAN: &str = "libkarac_runtime_tsan.a";
    #[cfg(not(windows))]
    const TSAN_UNICODE: &str = "libkarac_runtime_tsan_unicode.a";
    #[cfg(not(windows))]
    const TSAN_REGEX: &str = "libkarac_runtime_tsan_regex.a";
    #[cfg(not(windows))]
    const REGEX_UNICODE: &str = "libkarac_runtime_regex_unicode.a";
    #[cfg(not(windows))]
    const TSAN_REGEX_UNICODE: &str = "libkarac_runtime_tsan_regex_unicode.a";

    // Pick the archive name within a directory. An opt-in superset archive
    // (GPU / regex / Arrow) is a distinct artifact: only it resolves the symbol
    // family the program referenced, so it takes priority and never falls back
    // to min/full — those don't carry those symbols. Otherwise: lean first when
    // `prefer_min`, else the full archive.
    let pick = |dir: &std::path::Path| -> Option<String> {
        let special_name = match special {
            SpecialArchive::Gpu => Some(GPU),
            SpecialArchive::Regex => Some(REGEX),
            SpecialArchive::Arrow => Some(ARROW),
            SpecialArchive::Unicode => Some(UNICODE),
            SpecialArchive::Tsan => Some(TSAN),
            SpecialArchive::TsanUnicode => Some(TSAN_UNICODE),
            SpecialArchive::TsanRegex => Some(TSAN_REGEX),
            SpecialArchive::RegexUnicode => Some(REGEX_UNICODE),
            SpecialArchive::TsanRegexUnicode => Some(TSAN_REGEX_UNICODE),
            // No archive to find: refused below, even with KARAC_RUNTIME.
            SpecialArchive::TsanWithout(_) => return None,
            SpecialArchive::None => None,
        };
        if let Some(name) = special_name {
            let p = dir.join(name);
            return p.exists().then(|| p.to_string_lossy().into_owned());
        }
        if prefer_min {
            let m = dir.join(MIN);
            if m.exists() {
                return Some(m.to_string_lossy().into_owned());
            }
        }
        let f = dir.join(FULL);
        if f.exists() {
            return Some(f.to_string_lossy().into_owned());
        }
        None
    };

    if let SpecialArchive::TsanWithout(what) = special {
        return Err(format!(
            "a ThreadSanitizer build (`__mir-llvm-tsan`) of a program that uses {what} is not \
             supported: that opt-in archive has no TSan build. Run the program without \
             ThreadSanitizer, or check the code it shares with a program that does not use it"
        ));
    }

    // 1. Explicit override — honored verbatim (see doc comment above; no
    //    lean-sibling substitution, regardless of `prefer_min`).
    if let Ok(p) = std::env::var("KARAC_RUNTIME") {
        let path = std::path::Path::new(&p);
        if !path.exists() {
            return Err(format!("KARAC_RUNTIME set to {p} but file does not exist"));
        }
        return Ok(p);
    }

    // 2. Installed distribution: `<karac-binary-dir>/../lib/`.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            if let Some(found) = pick(&bin_dir.join("../lib")) {
                return Ok(found);
            }
        }
    }

    // 3. Development fallback: `<workspace>/target/release/`.
    let dev_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release");
    if let Some(found) = pick(&dev_dir) {
        return Ok(found);
    }

    if special == SpecialArchive::Gpu {
        return Err(
            "this program calls `gpu.dispatch`, which needs the GPU runtime archive \
             `libkarac_runtime_gpu.a` — not found. Build it with `cargo rustc -p karac-runtime \
             --release --features gpu --crate-type staticlib` then `cp target/release/\
             libkarac_runtime.a target/release/libkarac_runtime_gpu.a` (the `--features gpu` \
             build reuses the canonical archive name; the rename keeps it distinct from the \
             non-GPU archives). Or set KARAC_RUNTIME to an explicit gpu archive path. The GPU \
             archive carries the heavy wgpu backend, so it is opt-in — only programs that \
             dispatch to the GPU link it."
                .to_string(),
        );
    }
    if special == SpecialArchive::Regex {
        return Err(
            "this program uses `Regex.compile` / `is_match`, which needs the regex runtime \
             archive `libkarac_runtime_regex.a` — not found. Build it with `cargo rustc -p \
             karac-runtime --release --features regex --crate-type staticlib` then `cp \
             target/release/libkarac_runtime.a target/release/libkarac_runtime_regex.a` (the \
             `--features regex` build reuses the canonical archive name; the rename keeps it \
             distinct from the non-regex archives). Re-run the plain full build afterward so \
             the canonical name is the non-regex archive again. Or set KARAC_RUNTIME to an \
             explicit regex archive path. The regex archive carries the `regex` crate, so it \
             is opt-in — only programs that use Regex link it."
                .to_string(),
        );
    }
    if special == SpecialArchive::Arrow {
        return Err(
            "this program uses Arrow IPC interchange (`to_arrow_ipc`), which needs the arrow \
             runtime archive `libkarac_runtime_arrow.a` — not found. Build it with `cargo rustc \
             -p karac-runtime --release --features arrow --crate-type staticlib` then `cp \
             target/release/libkarac_runtime.a target/release/libkarac_runtime_arrow.a` (the \
             `--features arrow` build reuses the canonical archive name; the rename keeps it \
             distinct from the non-arrow archives). Re-run the plain full build afterward so the \
             canonical name is the non-arrow archive again. Or set KARAC_RUNTIME to an explicit \
             arrow archive path. The arrow archive carries the arrow-rs IPC crates, so it is \
             opt-in — only programs that serialize Arrow link it."
                .to_string(),
        );
    }
    if special == SpecialArchive::Unicode {
        return Err(
            "this program calls `String.normalize(form)`, which needs the Unicode runtime \
             archive `libkarac_runtime_unicode.a` — not found. Build it with `cargo rustc -p \
             karac-runtime --release --features unicode --crate-type staticlib` then `cp \
             target/release/libkarac_runtime.a target/release/libkarac_runtime_unicode.a` (the \
             `--features unicode` build reuses the canonical archive name; the rename keeps it \
             distinct from the non-Unicode archives). Re-run the plain full build afterward so \
             the canonical name is the non-Unicode archive again. Or set KARAC_RUNTIME to an \
             explicit unicode archive path. The Unicode archive carries the ICU normalization \
             tables, so it is opt-in — only programs that normalize link them."
                .to_string(),
        );
    }
    if special == SpecialArchive::RegexUnicode {
        return Err(
            "this program both uses `Regex` and calls `String.normalize(form)`, which needs the \
             runtime archive built with both features, `libkarac_runtime_regex_unicode.a` — not \
             found. Build it with `cargo rustc -p karac-runtime --release --features \
             regex,unicode --crate-type staticlib` then `cp target/release/libkarac_runtime.a \
             target/release/libkarac_runtime_regex_unicode.a`, and re-run the plain full build \
             afterward so the canonical name is the plain archive again. Or set KARAC_RUNTIME \
             to an explicit archive path. Each opt-in archive carries the whole runtime, so a \
             program that needs two links the one built with both."
                .to_string(),
        );
    }
    if special == SpecialArchive::Tsan {
        return Err(
            "a ThreadSanitizer build (`__mir-llvm-tsan`) needs the TSan runtime archive \
             `libkarac_runtime_tsan.a` — not found. Build it, with std instrumented too, with \
             `RUSTC_BOOTSTRAP=1 RUSTFLAGS=-Zsanitizer=thread cargo rustc \
             -Zbuild-std=std,panic_abort --target x86_64-unknown-linux-gnu -p karac-runtime \
             --release --target-dir target/tsan --crate-type staticlib` then `cp \
             target/tsan/x86_64-unknown-linux-gnu/release/libkarac_runtime.a \
             target/release/libkarac_runtime_tsan.a` (its own target dir, so the other archives \
             stay as they are; `rustup component add rust-src` once). Or set KARAC_RUNTIME to an \
             explicit TSan archive path."
                .to_string(),
        );
    }
    if special == SpecialArchive::TsanUnicode {
        return Err(
            "a ThreadSanitizer build (`__mir-llvm-tsan`) of a program that calls \
             `String.normalize(form)` needs the TSan unicode runtime archive \
             `libkarac_runtime_tsan_unicode.a` — not found. Build it, with std instrumented \
             too, with `RUSTC_BOOTSTRAP=1 RUSTFLAGS=-Zsanitizer=thread cargo rustc \
             -Zbuild-std=std,panic_abort --target x86_64-unknown-linux-gnu -p karac-runtime \
             --release --features unicode --target-dir target/tsan --crate-type staticlib` then \
             `cp target/tsan/x86_64-unknown-linux-gnu/release/libkarac_runtime.a \
             target/release/libkarac_runtime_tsan_unicode.a` (its own target dir, so the other \
             archives stay as they are). Or set KARAC_RUNTIME to an explicit archive path."
                .to_string(),
        );
    }
    if special == SpecialArchive::TsanRegex {
        return Err(
            "a ThreadSanitizer build (`__mir-llvm-tsan`) of a program that uses `Regex` needs \
             the TSan regex runtime archive `libkarac_runtime_tsan_regex.a` — not found. Build \
             it, with std instrumented too, with `RUSTC_BOOTSTRAP=1 RUSTFLAGS=-Zsanitizer=thread \
             cargo rustc -Zbuild-std=std,panic_abort --target x86_64-unknown-linux-gnu -p \
             karac-runtime --release --features regex --target-dir target/tsan --crate-type \
             staticlib` then `cp target/tsan/x86_64-unknown-linux-gnu/release/libkarac_runtime.a \
             target/release/libkarac_runtime_tsan_regex.a` (its own target dir, so the other \
             archives stay as they are). Or set KARAC_RUNTIME to an explicit archive path."
                .to_string(),
        );
    }
    if special == SpecialArchive::TsanRegexUnicode {
        return Err(
            "a ThreadSanitizer build (`__mir-llvm-tsan`) of a program that both uses `Regex` \
             and calls `String.normalize(form)` needs the TSan runtime archive \
             `libkarac_runtime_tsan_regex_unicode.a` — not found. Build it, with std \
             instrumented too, with `RUSTC_BOOTSTRAP=1 RUSTFLAGS=-Zsanitizer=thread cargo rustc \
             -Zbuild-std=std,panic_abort --target x86_64-unknown-linux-gnu -p karac-runtime \
             --release --features regex,unicode --target-dir target/tsan --crate-type staticlib` \
             then `cp target/tsan/x86_64-unknown-linux-gnu/release/libkarac_runtime.a \
             target/release/libkarac_runtime_tsan_regex_unicode.a` (its own target dir, so the \
             other archives stay as they are). Or set KARAC_RUNTIME to an explicit archive path."
                .to_string(),
        );
    }
    Err(
        "libkarac_runtime.a not found; set KARAC_RUNTIME or build the runtime crate (`cargo rustc -p karac-runtime --release --crate-type staticlib` — NOT plain `cargo build`, which co-emits the rlib and defeats the staticlib's dead-strip; see runtime/Cargo.toml). For the lean compute-only archive also build `--no-default-features --features net` and install it as `libkarac_runtime_min.a` alongside.".to_string(),
    )
}

/// The `frame-pointer` value an Apple target's ABI requires
/// (B-2026-11-12-10): every frame record linked through `x29` / `rbp`, which
/// the system's backtracers (`sample`, Instruments, crash reports) walk
/// without unwind tables. arm64 lets a leaf skip its record; x86_64 does
/// not. These are rustc's and clang's defaults for the same triples. `None`
/// elsewhere, where the frame pointer stays LLVM's to omit.
pub(crate) fn platform_frame_pointer(triple: &str) -> Option<&'static str> {
    if !triple.contains("-apple-") {
        return None;
    }
    if triple.starts_with("aarch64") || triple.starts_with("arm64") {
        Some("non-leaf")
    } else {
        Some("all")
    }
}

/// Gives every function `module` defines the frame pointer its target's
/// ABI requires ([`platform_frame_pointer`]), unless it already names one
/// (the sanitizer builds ask for `all`). `KARAC_MIR_FRAME_POINTER=0` leaves
/// them out. It lives here rather than beside its caller in `mir/` because
/// `library_prune`'s test reads every string literal there as a library
/// method name, and `all` is one.
pub(crate) fn mark_frame_pointers(llcx: &Context, module: &Module<'_>) {
    if std::env::var("KARAC_MIR_FRAME_POINTER").as_deref() == Ok("0") {
        return;
    }
    let Ok(tm) = create_target_machine() else {
        return;
    };
    let triple = tm.get_triple();
    let Some(kind) = platform_frame_pointer(&triple.as_str().to_string_lossy()) else {
        return;
    };
    let attr = llcx.create_string_attribute("frame-pointer", kind);
    for f in module.get_functions() {
        if f.count_basic_blocks() > 0
            && f.get_string_attribute(AttributeLoc::Function, "frame-pointer")
                .is_none()
        {
            f.add_attribute(AttributeLoc::Function, attr);
        }
    }
}

/// Dispatch on the active compilation target (phase-10 `--target`).
/// `Codegen::new` routes the module's triple + datalayout through this,
/// so swapping the target machine here re-points the whole emission
/// path — datalayout included, which `llvm.coro.size` folds against
/// (the eba48194 lesson: an unset/wrong layout under-allocates coro
/// frames).
pub(crate) fn create_target_machine() -> Result<TargetMachine, String> {
    create_target_machine_with_cpu(crate::target::target_cpu_override())
}

/// `cpu_override` swaps the CPU baseline while keeping every other
/// target-machine parameter (triple, features, reloc model) at the
/// per-target default — the `--target-cpu` contract (design.md § CPU
/// Baseline Targeting): widening or narrowing the baseline is the
/// user's call, the rest of the machine configuration is not. The
/// `--target-features` override (its sibling chain) is read inside the
/// per-target constructors and *appended* after the default features.
fn create_target_machine_with_cpu(cpu_override: Option<&str>) -> Result<TargetMachine, String> {
    if crate::target::active_target_is_wasm() {
        create_wasm_target_machine(cpu_override)
    } else {
        create_native_target_machine(cpu_override)
    }
}

/// Combine the per-target default features with the `--target-features`
/// override: defaults first, user list appended — LLVM applies feature
/// flags in order with last-wins resolution, so a user `-feat` genuinely
/// disables a table default (e.g. `-outline-atomics` on aarch64-linux)
/// and the default can never silently re-override the user.
fn combined_features(default_features: &str) -> String {
    match crate::target::target_features_override() {
        None => default_features.to_string(),
        Some(user) if default_features.is_empty() => user.to_string(),
        Some(user) => format!("{default_features},{user}"),
    }
}

/// Print LLVM's supported-CPU table for the active target to stderr
/// (the `karac build --target-cpu=help` listing, mirroring `rustc -C
/// target-cpu=help`). Constructing a target machine with the
/// pseudo-CPU `"help"` makes LLVM's `MCSubtargetInfo` dump the
/// registry — `Available CPUs for this target:` followed by one
/// two-space-indented `<name> - <desc>` line per CPU, then the
/// features table. There is no LLVM-C API for this list (rustc carries
/// a custom C++ shim); the stderr dump is the only portable channel,
/// which is also why validation (`validate_target_cpu`) captures it
/// from a child process instead of in-process.
pub fn print_target_cpu_listing() {
    // One dump serves both `--target-cpu=help` and
    // `--target-features=help`: MCSubtargetInfo prints the CPUs table
    // and the features table together.
    eprintln!(
        "Supported CPUs and features for target `{}`:",
        target_label()
    );
    let _ = create_target_machine_with_cpu(Some("help"));
}

/// `karac build --target-cpu=help` / `--target-features=help`: the
/// listing on stdout, where a list a user asked for belongs (design.md
/// § CPU baseline targeting, B-2026-11-05-12). LLVM writes the dump to
/// stderr in-process, so it is taken from the `__list-target-cpus` child
/// [`capture_help_listing`] runs; when that yields nothing, the dump goes
/// to stderr as before.
pub fn print_target_cpu_help() {
    // The child's listing opens with the header line already. A native
    // build's listing names `native` and carries the wasm32 registry after
    // its own (design.md § CPU baseline).
    match capture_help_listing(crate::target::active_target())
        .filter(|l| l.contains("Available CPUs"))
    {
        Some(listing) => {
            print!("{listing}");
            if !crate::target::active_target_is_wasm() && crate::target::cross_triple().is_none() {
                println!(
                    "\n`native` is also accepted: this host's CPU (`{}`) and its features.",
                    host_cpu().0
                );
                if let Some(wasm) =
                    capture_help_listing("wasm_wasi").filter(|l| l.contains("Available CPUs"))
                {
                    print!("\n{wasm}");
                }
            }
        }
        None => print_target_cpu_listing(),
    }
}

/// Target machine for the wasm targets (`wasm_wasi`, `wasm_browser` —
/// both wasip1 modules in v1): wasm32 with the WASI preview-1 OS tag —
/// matches rustc's `wasm32-wasip1` llvm-target and the triple the
/// runtime archive (`libkarac_runtime_wasm.a`) is built for. CPU
/// baseline `generic`. Static reloc: `wasm-ld` links a non-relocatable
/// module; PIC is only for shared-library wasm.
fn create_wasm_target_machine(cpu_override: Option<&str>) -> Result<TargetMachine, String> {
    Target::initialize_webassembly(&InitializationConfig::default());

    let triple = inkwell::targets::TargetTriple::create("wasm32-wasip1");
    let target =
        Target::from_triple(&triple).map_err(|e| format!("Failed to get wasm32 target: {}", e))?;

    target
        .create_target_machine(
            &triple,
            cpu_override.unwrap_or("generic"),
            // `+simd128` by default: WASM SIMD-128 is a first-class
            // lowering target (design.md § Portable SIMD; phase-10 WASM
            // SIMD-128 entry) and part of the WASM 2.0 baseline every
            // current engine ships, so `Vector[T, N]` ops select single
            // `v128` instructions up to 128 bits and split under tier 2
            // above that. Hosts without SIMD-128 reject a module
            // containing `v128` at validation (the feature is
            // module-granular, not per-instruction), so the
            // portable-by-guarantee fallback is the opt-out *build*:
            // `--target-features=-simd128` appends after this default
            // and wins (last-wins resolution — `combined_features`),
            // and LLVM then scalarizes every vector op into an
            // MVP-clean module. The `#[require_simd]` / `--simd-report`
            // target model mirrors this default+override chain via
            // `target::wasm_simd128_enabled`.
            &combined_features("+simd128"),
            backend_optimization_level(),
            RelocMode::Default,
            CodeModel::Default,
        )
        .ok_or_else(|| "Failed to create wasm32 target machine".to_string())
}

fn create_native_target_machine(cpu_override: Option<&str>) -> Result<TargetMachine, String> {
    create_native_target_machine_at(cpu_override, backend_optimization_level())
}

/// The host target machine with LLVM's `-O0` code generator (FastISel), for a
/// module that runs no IR optimisation anyway. The AddressSanitizer lane
/// needs it: SelectionDAG instruction selection is quadratic in the size of
/// one basic block, and the ASan pass puts every alloca's shadow poisoning in
/// the entry block, so a 500-statement function spent 80 of its 83 s there
/// (B-2026-10-18-29).
pub(crate) fn create_unoptimized_target_machine() -> Result<TargetMachine, String> {
    create_native_target_machine_at(
        crate::target::target_cpu_override(),
        OptimizationLevel::None,
    )
}

/// Whether LLVM has a backend for `triple` (B-2026-11-15-52): the build
/// refuses one it has not before any pass runs.
pub fn llvm_knows_triple(triple: &str) -> bool {
    Target::initialize_all(&InitializationConfig::default());
    Target::from_triple(&inkwell::targets::TargetTriple::create(triple)).is_ok()
}

fn create_native_target_machine_at(
    cpu_override: Option<&str>,
    level: OptimizationLevel,
) -> Result<TargetMachine, String> {
    let triple = match crate::target::cross_triple() {
        // Only a cross build pays for initialising the other targets.
        Some(t) => {
            Target::initialize_all(&InitializationConfig::default());
            inkwell::targets::TargetTriple::create(t)
        }
        None => {
            Target::initialize_native(&InitializationConfig::default())
                .map_err(|e| format!("Failed to initialize native target: {}", e))?;
            TargetMachine::get_default_triple()
        }
    };
    let target = Target::from_triple(&triple).map_err(|e| match crate::target::cross_triple() {
        Some(t) => format!("LLVM has no target for the triple `{t}`: {e}"),
        None => format!("Failed to get target: {}", e),
    })?;

    let triple_str = triple.as_str().to_str().unwrap_or("");
    // A CPU override swaps the CPU only; the table's default *features*
    // string stays (rustc's `-C target-cpu` posture — target-spec
    // features apply regardless of the CPU choice). E.g. on
    // aarch64-linux, `--target-cpu=neoverse-v1` keeps
    // `+outline-atomics`. A `--target-features` override appends after
    // the defaults (last-wins — see `combined_features`).
    let (default_cpu, default_features) = default_cpu_and_features(triple_str);
    let cpu = cpu_override.unwrap_or(default_cpu);
    let features = combined_features(default_features);

    target
        .create_target_machine(
            &triple,
            cpu,
            &features,
            level,
            // PIC, not `Default`. The link step (`link_executable_impl`)
            // invokes `cc` with no `-no-pie`, and every modern toolchain
            // defaults `cc` to producing a PIE — so the object we emit must
            // be position-independent. Under `RelocMode::Default`, LLVM picks
            // a Static reloc model on `x86_64-*-linux`, which emits absolute
            // 32-bit relocations (`R_X86_64_32`) against `.rodata` string
            // literals; the default-PIE `ld` then rejects the link with
            // "can not be used when making a PIE object". AArch64 dodged this
            // because its ADRP/ADD addressing is PC-relative even under Static
            // reloc, so the bug only surfaced on the first x86_64-Linux build.
            // PIC matches what rustc/clang emit for all our Tier-1 targets and
            // is a no-op on Darwin (which is PIC-only regardless), so setting
            // it unconditionally fixes x86_64-Linux without regressing the
            // arm64-Linux / macOS paths — and yields ASLR-enabled binaries.
            RelocMode::PIC,
            CodeModel::Default,
        )
        .ok_or_else(|| "Failed to create target machine".to_string())
}

/// Per-target CPU + feature defaults, mirroring rustc's target-spec baselines.
///
/// LLVM's `"generic"` default emits ARMv8.0-A on aarch64 and v1 AMD64 on
/// x86_64 — strictly conservative, but on `aarch64-apple-darwin` that means
/// shipping pre-M1 instructions to a fleet where every device is M1 or newer.
/// rustc encodes the right per-target baseline in its target-spec JSON; this
/// table mirrors those values so karac-built binaries don't lag what every
/// other shipping compiler produces.
///
/// Override via `--target-cpu` / `KARAC_TARGET_CPU` / `[profile.release] target-cpu`
/// in `kara.toml` (precedence in that order) swaps the CPU while keeping
/// this table's features string — see `create_native_target_machine` and
/// `cli.rs::apply_target_cpu_override`. The fallback `("generic", "")` is
/// intentional for unknown triples: better a portable binary than one
/// that won't load.
///
/// See `design.md § CPU Baseline Targeting`.
pub(crate) fn default_cpu_and_features(triple: &str) -> (&'static str, &'static str) {
    // Triples vary in suffix shape (`arm64-apple-darwin25.0.0` vs
    // `aarch64-apple-darwin`), so match on the arch prefix and OS
    // substring instead of equality on the full string.
    let is_aarch64 = triple.starts_with("aarch64-") || triple.starts_with("arm64-");
    let is_x86_64 = triple.starts_with("x86_64-");
    let is_darwin = triple.contains("-apple-darwin");
    let is_linux = triple.contains("-linux-");

    match (is_aarch64, is_x86_64, is_darwin, is_linux) {
        (true, false, true, false) => ("apple-m1", ""),
        (true, false, false, true) => ("generic", "+v8a,+outline-atomics"),
        (false, true, false, true) => ("x86-64-v2", ""),
        (false, true, true, false) => ("x86-64-v2", ""),
        _ => ("generic", ""),
    }
}

/// The build host's CPU and feature string, as LLVM detects them: what
/// `--target-cpu=native` builds for (design.md § CPU baseline).
pub fn host_cpu() -> (String, String) {
    (
        TargetMachine::get_host_cpu_name().to_string(),
        TargetMachine::get_host_cpu_features().to_string(),
    )
}

/// Validate a `--target-cpu` value against LLVM's CPU registry for the
/// active target. `Err` carries the full user-facing diagnostic
/// (unknown name + the supported listing — the tracker's `rustc -C
/// target-cpu=help` mirror).
///
/// Mechanism: LLVM-C has no CPU-listing or `has_known_cpu` API, and on
/// an unknown CPU `createTargetMachine` merely warns on stderr and
/// falls back to generic — exactly the silent baseline-neutering this
/// validation exists to close. The registry's only portable channel is
/// MCSubtargetInfo's stderr dump on the pseudo-CPU `"help"`, so karac
/// re-invokes itself (`__list-target-cpus <target>`, a hidden argv
/// handled in `cli/args.rs`) and parses the child's stderr. If the
/// child can't run or its output doesn't parse (e.g. library consumers
/// whose `current_exe` is not karac), validation degrades to
/// pass-through — LLVM's own warn-and-ignore still surfaces the typo
/// at codegen, just without the hard stop.
pub fn validate_target_cpu(cpu: &str) -> Result<(), String> {
    let Some(known) = supported_target_cpus() else {
        return Ok(());
    };
    if known.iter().any(|k| k == cpu) {
        return Ok(());
    }
    Err(format!(
        "error: unknown CPU '{}' for target `{}`.\nSupported CPUs: {}\nhint: run `karac build --target-cpu=help` for the annotated listing",
        cpu,
        target_label(),
        known.join(", "),
    ))
}

/// The target a CPU or feature is named against: a cross build's triple,
/// else the v1 target name.
fn target_label() -> &'static str {
    crate::target::cross_triple().unwrap_or_else(crate::target::active_target)
}

/// Validate a `--target-features` value against LLVM's feature registry
/// for the active target — the `validate_target_cpu` sibling, with one
/// extra layer: token *shape*. Every comma-separated entry must carry
/// an explicit `+` or `-` prefix (LLVM's feature-string grammar; a bare
/// name would be silently meaningless) and name a registered feature.
/// LLVM's native behavior on an unknown feature is warn-and-ignore —
/// the same silent neutering the CPU validation closes. Registry
/// capture rides the same `__list-target-cpus` child dump (its
/// `Available features` section); unavailable → shape checks still
/// apply, membership degrades to pass-through.
pub fn validate_target_features(features: &str) -> Result<(), String> {
    let known = supported_target_features();
    for token in features.split(',') {
        let token = token.trim();
        if token.is_empty() {
            return Err(format!(
                "error: empty entry in --target-features '{features}' — use a comma-separated list like +aes,-sve"
            ));
        }
        let Some(name) = token.strip_prefix('+').or_else(|| token.strip_prefix('-')) else {
            return Err(format!(
                "error: --target-features entry '{token}' is missing its '+' or '-' prefix — write '+{token}' to enable or '-{token}' to disable"
            ));
        };
        if let Some(ref known) = known {
            if !known.iter().any(|k| k == name) {
                return Err(format!(
                    "error: unknown feature '{}' for target `{}`.\nSupported features: {}\nhint: run `karac build --target-features=help` for the annotated listing",
                    name,
                    target_label(),
                    known.join(", "),
                ));
            }
        }
    }
    Ok(())
}

/// Capture the active target's CPU registry by re-invoking karac with
/// the hidden `__list-target-cpus` argv and parsing the child's stderr
/// dump. `None` when the listing is unavailable (spawn failure, non-
/// karac `current_exe`, non-llvm child) — callers degrade gracefully.
fn supported_target_cpus() -> Option<Vec<String>> {
    let names =
        parse_cpu_names_from_help_listing(&capture_help_listing(crate::target::active_target())?);
    if names.is_empty() {
        None
    } else {
        Some(names)
    }
}

/// Capture the active target's feature registry — same child dump as
/// `supported_target_cpus`, parsing the `Available features` section.
fn supported_target_features() -> Option<Vec<String>> {
    let names = parse_feature_names_from_help_listing(&capture_help_listing(
        crate::target::active_target(),
    )?);
    if names.is_empty() {
        None
    } else {
        Some(names)
    }
}

/// Re-invoke karac with the hidden `__list-target-cpus` argv and return
/// the child's stderr (the MCSubtargetInfo dump: CPUs table + features
/// table). `None` on spawn failure.
fn capture_help_listing(target: &str) -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["__list-target-cpus", target]);
    if let Some(t) =
        crate::target::cross_triple().filter(|_| target == crate::target::active_target())
    {
        cmd.arg(t);
    }
    let out = cmd.output().ok()?;
    Some(String::from_utf8_lossy(&out.stderr).into_owned())
}

/// Extract CPU names from MCSubtargetInfo's `"help"` dump. The shape
/// (LLVM 18, `MCSubtargetInfo.cpp::Help`):
///
/// ```text
/// Available CPUs for this target:
///
///   apple-m1        - Select the apple-m1 processor.
///   ...
///
/// Available features for this target:
/// ```
///
/// Names are the first token of two-space-indented lines between the
/// CPUs header and the features header; everything else (headers,
/// blank lines, the `Use +feature…` trailer) is dropped.
fn parse_cpu_names_from_help_listing(listing: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut in_cpu_section = false;
    for line in listing.lines() {
        if line.starts_with("Available CPUs") {
            in_cpu_section = true;
            continue;
        }
        if line.starts_with("Available features") {
            break;
        }
        if !in_cpu_section {
            continue;
        }
        if let Some(rest) = line.strip_prefix("  ") {
            if let Some(name) = rest.split_whitespace().next() {
                names.push(name.to_string());
            }
        }
    }
    names
}

/// Extract feature names from the same MCSubtargetInfo dump — the
/// `Available features for this target:` section that
/// `parse_cpu_names_from_help_listing` deliberately stops at. Ends at
/// the `Use +feature…` trailer (its lines are not two-space-indented,
/// so the indent filter would drop them anyway; the explicit break
/// documents the boundary).
fn parse_feature_names_from_help_listing(listing: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut in_features_section = false;
    for line in listing.lines() {
        if line.starts_with("Available features") {
            in_features_section = true;
            continue;
        }
        if line.starts_with("Use +feature") {
            break;
        }
        if !in_features_section {
            continue;
        }
        if let Some(rest) = line.strip_prefix("  ") {
            if let Some(name) = rest.split_whitespace().next() {
                names.push(name.to_string());
            }
        }
    }
    names
}

/// Resolve the optimization level used by both the **target machine** (LLVM
/// backend codegen quality) and the mid-end **pass pipeline** (the
/// `default<…>` string passed to `Module::run_passes`). They must stay in
/// sync — emitting `-O0`-level pass-pipeline output into a `-O2`-level
/// backend (or vice versa) leaves performance on the table without saving
/// compile time.
///
/// Reads the `KARAC_OPT_LEVEL` env var (set per-invocation, not cached at
/// compiler-binary build time):
///
/// | env value | backend `OptimizationLevel` | pass-pipeline string |
/// |-----------|------------------------------|----------------------|
/// | `0`       | `None`                       | (passes skipped)     |
/// | `1`       | `Less`                       | `default<O1>`        |
/// | unset / `2` | `Default`                       | `default<O2>` *(default)* |
/// | `3`       | `Aggressive`                 | `default<O3>`        |
///
/// `karac build -O<n>` sets it; the CLI refuses any other value before a
/// build starts (`cli::args::check_opt_level_env`, review-thread ruling
/// 2026-11-16), so the fallback below only serves library callers.
pub(crate) fn read_opt_level_env() -> &'static str {
    // OnceLock cache so repeated `karac build` invocations within one
    // compiler-process lifetime (e.g., tests that compile many .kara files)
    // observe a stable level. Test-only `read_opt_level_env_uncached` —
    // mirrors the `KARAC_RUNTIME_DEBUG_METADATA` cache pattern.
    static CACHE: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    CACHE.get_or_init(read_opt_level_env_uncached)
}

pub(crate) fn read_opt_level_env_uncached() -> &'static str {
    match std::env::var("KARAC_OPT_LEVEL").as_deref() {
        Ok("0") => "0",
        Ok("1") => "1",
        Ok("3") => "3",
        // Unset or "2": the `-O2` mid-end pipeline. See the table above.
        _ => "2",
    }
}

pub(crate) fn backend_optimization_level() -> OptimizationLevel {
    match read_opt_level_env() {
        "0" => OptimizationLevel::None,
        "1" => OptimizationLevel::Less,
        "3" => OptimizationLevel::Aggressive,
        _ => OptimizationLevel::Default,
    }
}

/// Which dependency's `[link]` table names a library the linker could not
/// find, as a closing line, or nothing: the program's own `kara.toml` is
/// where the reader looks otherwise (review-thread ruling 2026-12-02).
fn dependency_link_note(stderr: &str) -> String {
    let Some(link) = crate::target::native_link_config() else {
        return String::new();
    };
    let mut out = String::new();
    for (lib, package) in &link.origins {
        if stderr.contains(&format!("-l{lib}")) || stderr.contains(&format!("library '{lib}'")) {
            out.push_str(&format!(
                "(the library `{lib}` is named by the dependency `{package}`'s [link] table)\n"
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        default_cpu_and_features, format_wasm_link_error, native_special_archive,
        parse_cpu_names_from_help_listing, parse_feature_names_from_help_listing,
        resolve_runtime_path, symbol_listing_references_gpu, symbol_listing_references_tls,
        wasm_opt_in_archive_name, wasm_opt_in_recipe, SpecialArchive,
    };

    /// B-2026-12-04-16: a program that both matches and normalizes takes the
    /// archive built with both features, on a plain link and a TSan one;
    /// either alone keeps its own; the GPU and Arrow supersets still win.
    #[test]
    fn regex_and_unicode_together_take_the_combined_archive() {
        let both = "U karac_regex_is_match\nU karac_unicode_normalize_mir\n";
        let regex = "U karac_regex_is_match\n";
        let unicode = "U karac_unicode_normalize_mir\n";
        let pick = |nm: &str, tsan| native_special_archive(Some(nm), tsan);
        assert!(pick(both, false) == SpecialArchive::RegexUnicode);
        assert!(pick(both, true) == SpecialArchive::TsanRegexUnicode);
        assert!(pick(regex, false) == SpecialArchive::Regex);
        assert!(pick(unicode, false) == SpecialArchive::Unicode);
        assert!(pick(regex, true) == SpecialArchive::TsanRegex);
        assert!(pick(unicode, true) == SpecialArchive::TsanUnicode);
        assert!(pick("U karac_mir_alloc\n", false) == SpecialArchive::None);
        let gpu = format!("{both}U karac_runtime_gpu_dispatch\n");
        assert!(pick(&gpu, false) == SpecialArchive::Gpu);
        assert_eq!(
            wasm_opt_in_archive_name(false, SpecialArchive::RegexUnicode).as_deref(),
            Some("libkarac_runtime_wasm_regex_unicode.a")
        );
        assert_eq!(
            wasm_opt_in_archive_name(true, SpecialArchive::RegexUnicode).as_deref(),
            Some("libkarac_runtime_wasm_threads_regex_unicode.a")
        );
        let recipe = wasm_opt_in_recipe(true, SpecialArchive::RegexUnicode, "x.a");
        assert!(
            recipe.contains("--features wasm-threads,regex,unicode"),
            "{recipe}"
        );
    }

    /// B-2026-11-15-92: a TSan link of a program that needs an opt-in with
    /// no TSan build is refused naming the opt-in, before `KARAC_RUNTIME`
    /// or any archive is consulted, never left to the linker's raw
    /// `undefined reference`.
    #[test]
    fn tsan_link_of_an_opt_in_without_a_tsan_build_is_refused_by_name() {
        for what in [
            "`gpu.dispatch` (the GPU archive)",
            "Arrow IPC (the arrow archive)",
        ] {
            let err = resolve_runtime_path(false, SpecialArchive::TsanWithout(what)).unwrap_err();
            assert!(err.contains(what) && err.contains("no TSan build"), "{err}");
        }
    }

    /// B-2026-11-13-1: the wasm opt-in archives' names, and the recipe a
    /// missing one fails with, which names the right triple and features.
    #[test]
    fn wasm_opt_in_archive_names_and_recipes() {
        let cases = [
            (
                false,
                SpecialArchive::Regex,
                "libkarac_runtime_wasm_regex.a",
            ),
            (
                false,
                SpecialArchive::Unicode,
                "libkarac_runtime_wasm_unicode.a",
            ),
            (
                true,
                SpecialArchive::Regex,
                "libkarac_runtime_wasm_threads_regex.a",
            ),
            (
                true,
                SpecialArchive::Unicode,
                "libkarac_runtime_wasm_threads_unicode.a",
            ),
        ];
        for (threaded, special, want) in cases {
            assert_eq!(
                wasm_opt_in_archive_name(threaded, special).as_deref(),
                Some(want)
            );
        }
        for special in [
            SpecialArchive::None,
            SpecialArchive::Gpu,
            SpecialArchive::Arrow,
        ] {
            assert_eq!(wasm_opt_in_archive_name(false, special), None);
        }
        let r = wasm_opt_in_recipe(
            false,
            SpecialArchive::Unicode,
            "libkarac_runtime_wasm_unicode.a",
        );
        assert!(r.contains("`String.normalize(form)`"), "{r}");
        assert!(r.contains("--target wasm32-wasip1 --no-default-features --features unicode --crate-type staticlib"), "{r}");
        assert!(r.contains("target/wasm32-wasip1/release/libkarac_runtime.a target/release/libkarac_runtime_wasm_unicode.a"), "{r}");
        let r = wasm_opt_in_recipe(
            true,
            SpecialArchive::Regex,
            "libkarac_runtime_wasm_threads_regex.a",
        );
        assert!(r.contains("`Regex.compile`"), "{r}");
        assert!(r.contains("--target wasm32-wasip1-threads --no-default-features --features wasm-threads,regex"), "{r}");
    }

    #[test]
    fn wasm_link_error_appends_version_drift_hint() {
        // B-2026-07-17-5: the `__wasm_first_page_end` undefined-symbol failure
        // (a stale wasm-ld vs the toolchain's newer wasi-libc) gets an
        // actionable hint pointing at the version-matched rustup linker.
        let stderr = b"rust-lld: error: dlmalloc.c.obj: undefined symbol: __wasm_first_page_end\n";
        let msg = format_wasm_link_error("wasm-ld failed", stderr);
        assert!(msg.contains("__wasm_first_page_end"));
        assert!(msg.contains("hint:"));
        assert!(msg.contains("rust-lld"));
        assert!(msg.contains("KARAC_WASM_LD"));
    }

    #[test]
    fn wasm_link_error_no_hint_for_unrelated_failure() {
        // An ordinary link failure (a missing runtime symbol) carries no hint —
        // the drift hint would be a misleading red herring.
        let stderr = b"rust-lld: error: undefined symbol: karac_free_buf\n";
        let msg = format_wasm_link_error("wasm-ld failed", stderr);
        assert!(msg.contains("karac_free_buf"));
        assert!(!msg.contains("hint:"));
    }

    #[test]
    fn gpu_symbol_reference_detected() {
        // A `gpu.dispatch` program's object references the runtime GPU entry
        // point → link the wgpu-backed `libkarac_runtime_gpu.a`.
        let listing = "                 U _karac_runtime_gpu_f32_map\n\
                       0000000000000000 T _main\n";
        assert!(symbol_listing_references_gpu(listing));
    }

    #[test]
    fn non_gpu_listing_not_detected() {
        // A compute-only program references no GPU symbol → normal archive.
        let listing = "                 U _malloc\n\
                       0000000000000000 T _main\n\
                       U _karac_runtime_channel_new\n";
        assert!(!symbol_listing_references_gpu(listing));
        assert!(!symbol_listing_references_gpu(""));
    }

    #[test]
    fn cpu_help_listing_parse_extracts_names_and_stops_at_features() {
        // Canned MCSubtargetInfo "help" dump shape (LLVM 18): names are
        // the first token of two-space-indented lines between the CPUs
        // header and the features header; headers, blank lines, and
        // everything from the features section on (including feature
        // names, which would otherwise pollute the valid-CPU set) are
        // dropped.
        let listing = "\
Supported CPUs for target `native`:
Available CPUs for this target:

  apple-m1        - Select the apple-m1 processor.
  apple-m2        - Select the apple-m2 processor.
  generic         - Select the generic processor.

Available features for this target:

  aes             - Enable AES support.

Use +feature to enable a feature, or -feature to disable it.
For example, llc -mcpu=mycpu -mattr=+feature1,-feature2
";
        assert_eq!(
            parse_cpu_names_from_help_listing(listing),
            vec!["apple-m1", "apple-m2", "generic"],
        );
    }

    #[test]
    fn cpu_help_listing_parse_handles_garbage() {
        // No CPUs header → nothing parsed (the validate caller treats
        // an empty parse as "listing unavailable" and passes through).
        assert!(parse_cpu_names_from_help_listing("").is_empty());
        assert!(
            parse_cpu_names_from_help_listing("running 0 tests\n\ntest result: ok.\n").is_empty()
        );
    }

    #[test]
    fn feature_help_listing_parse_extracts_features_only() {
        // The features parser is the CPU parser's mirror: it skips the
        // CPUs section entirely (CPU names must not pollute the valid-
        // feature set) and stops at the `Use +feature…` trailer.
        let listing = "\
Supported CPUs and features for target `native`:
Available CPUs for this target:

  apple-m1        - Select the apple-m1 processor.

Available features for this target:

  aes             - Enable AES support.
  outline-atomics - Enable out of line atomics to support LSE instructions.

Use +feature to enable a feature, or -feature to disable it.
For example, llc -mcpu=mycpu -mattr=+feature1,-feature2
";
        assert_eq!(
            parse_feature_names_from_help_listing(listing),
            vec!["aes", "outline-atomics"],
        );
        // Garbage → empty (validation degrades to pass-through).
        assert!(parse_feature_names_from_help_listing("").is_empty());
    }

    #[test]
    fn tls_detection_flags_client_tls_https_ws_symbols() {
        // Each TLS-only symbol (as `nm` would print it, Mach-O `_` prefix)
        // must route a program to the full archive.
        for sym in [
            "0000000000000000 U _karac_runtime_tls_config_new",
            "                 U _karac_runtime_tls_client_connect",
            "                 U _karac_runtime_serve_https",
            "                 U _karac_runtime_http_client_get",
            "                 U _karac_runtime_http_client_post",
            "                 U _karac_runtime_http_builder_send",
            "                 U _karac_runtime_ws_accept_tls",
        ] {
            assert!(
                symbol_listing_references_tls(sym),
                "expected TLS detection for `{sym}`"
            );
        }
    }

    #[test]
    fn tls_detection_does_not_flag_compute_or_plain_server_symbols() {
        // The lean archive keeps plain HTTP serving, TCP, plain WS, JSON,
        // par, map, string, and the server-side request/response getters —
        // none of these may trip TLS detection (the discriminator is the
        // `_https` suffix and the `_client_`/`_builder_` infixes).
        let listing = "\
                 U _karac_par_reduce\n\
                 U _karac_par_run\n\
                 U _karac_map_new\n\
                 U _karac_string_clone\n\
                 U _karac_runtime_serve_http\n\
                 U _karac_runtime_serve_http_static\n\
                 U _karac_runtime_http_request_path\n\
                 U _karac_runtime_http_request_method\n\
                 U _karac_runtime_http_response_set_body\n\
                 U _karac_runtime_http_response_header\n\
                 U _karac_runtime_ws_accept\n\
                 U _karac_runtime_tcp_bind\n\
                 U _karac_runtime_json_parse\n";
        assert!(
            !symbol_listing_references_tls(listing),
            "compute / plain-server symbols must not trip TLS detection"
        );
    }

    #[test]
    fn tls_detection_empty_listing_is_tls_free() {
        assert!(!symbol_listing_references_tls(""));
    }

    #[test]
    fn aarch64_apple_darwin_defaults_to_apple_m1() {
        assert_eq!(
            default_cpu_and_features("aarch64-apple-darwin"),
            ("apple-m1", "")
        );
        // Tolerate inkwell's `arm64-apple-darwin25.0.0` shape too.
        assert_eq!(
            default_cpu_and_features("arm64-apple-darwin25.0.0"),
            ("apple-m1", "")
        );
    }

    #[test]
    fn aarch64_linux_keeps_generic_with_v8a_features() {
        assert_eq!(
            default_cpu_and_features("aarch64-unknown-linux-gnu"),
            ("generic", "+v8a,+outline-atomics")
        );
    }

    #[test]
    fn x86_64_defaults_to_the_v2_baseline() {
        // design.md § CPU baseline: x86-64-v2 is the x86_64 floor on Linux
        // and macOS alike (review-thread ruling 2026-11-16, B-2026-11-16-201).
        assert_eq!(
            default_cpu_and_features("x86_64-unknown-linux-gnu"),
            ("x86-64-v2", "")
        );
        assert_eq!(
            default_cpu_and_features("x86_64-apple-darwin"),
            ("x86-64-v2", "")
        );
    }

    #[test]
    fn unknown_triple_falls_back_to_generic() {
        assert_eq!(
            default_cpu_and_features("riscv64-unknown-elf"),
            ("generic", "")
        );
    }
}
