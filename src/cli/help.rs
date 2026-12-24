pub(super) fn print_help() {
    println!(
        "\
karac - The Kara language compiler

USAGE:
    karac <command> [options] <file.kara>
    karac <file.kara>                  (shorthand for 'karac run')

COMMANDS:
    run <file>        Run a .kara program
    run --example NAME
                      Run an example from the examples/ directory.
                      Single-file examples: examples/<NAME>.kara
                      Project examples:     examples/<NAME>/src/main.kara
    check [file]      Type-check without executing. With no <file>, checks
                      the whole project. `--platform=<linux|macos|windows|
                      wasm>` picks which platform-suffixed files are read
                      (default: `_wasm` under a wasm target, else the host);
                      `--platform=all` sweeps every one, which is how a
                      platform split is verified to cover every OS from a
                      single machine. `--targets=<a,b>` / `--targets=all`
                      sweeps the named compilation targets, as does a manifest
                      `[build] targets` list.
    build [file]      Compile (check + effects + ownership).
                      With no <file>, builds the current project: walks up
                      from CWD to find `kara.toml` and compiles every
                      `.kara` under `src/`.
    init [<name>]     Scaffold a new Kāra project. Bare `karac init`
                      scaffolds into the current directory; `karac init
                      <name>` creates `./<name>/` and scaffolds there.
                      Flags: --bin (default), --lib, or --backend;
                      --force overrides the abort when kara.toml /
                      src/main.kara / src/lib.kara already exist in the
                      CWD form.
    new <name>        Create a new Kāra project in `./<name>/`. Mirrors
                      `cargo new` vs `cargo init`: positional name
                      required; --backend (default) for HTTP server
                      skeleton, --lib for library, --cli for command-
                      line tool. --data is reserved for a data-pipeline
                      scaffold that is not in this release.
    test [<filter>]   Run the project's tests. Walks the project root,
                      discovers `_test.kara` files, and runs every
                      `test \"case name\" {{ body }}` declaration, each as
                      its own run. Output is JSONL on stdout (see
                      `docs/design.md § Testing`). Optional positional
                      substring filter matches against each case's name
                      string.
    query <kind> <target>
                      Query compiler analysis. Per-function kinds take
                      `<file>.<function>` as target; `effects`,
                      `ownership` and `concurrency` also take a bare
                      `<file>`, for every function; `cost-summary` takes
                      a bare `<file>` (whole-file aggregate).
                        effects          - inferred and declared effects
                        ownership        - parameter modes
                        concurrency      - parallelization opportunities
                        cost-summary     - static counts of compiler-emitted
                                           silent runtime costs (RC ops,
                                           Arc-provider wraps, borrow flags)
                        monomorphization - per-generic instantiation counts
                                           + per-instance type tuples
                        affected-by      - call-graph reach query (callers,
                                           callees, reaching tests)
    catalog <file>    Emit the file's public API surface as JSONL on stdout
                      (one record per exported item with signature shape,
                      generics, parameters with modes, return type,
                      declared effects, refinement constraints, and span).
    explain <name>    Explain a diagnostic code (`E0200`), a diagnostic
                      class (`TYPE_MISMATCH`), or a concept (`closures`)
                      — the taxonomy is detected from the name, so a
                      token copied out of `check --output=json` works
                      directly. Explicit forms: --code= / --class= /
                      --concept=. Run `karac explain --help` for the
                      catalogue's coverage.
    lint --list       List every lint with its default level and what it
                      reports; --output=json for the registry as JSON.
    fmt [<path>]      Format a .kara file, or with no path the package
    debug <record>    Render a panic record as a human-readable report:
                      the `karac run --output=json` document of a run that
                      panicked (a file, or `-` for stdin); --output=json
                      re-emits the structured form.
    fix [<file>]      Apply machine-applicable suggestions (e.g. resolver
                      `did you mean` corrections) to a .kara file, or with
                      no file to every file of the package. Use
                      --dry-run to preview without writing.
    migrate shared-to-par <Type> [<file>]
                      Preemptively migrate a `shared struct` to `sync struct`.
                      Rewrites the type definition (keyword rename, `mut `
                      strip, `Mutex[T]` wrap on every mut field) and every
                      consumer site (assigns, compound-assigns, reads and
                      method calls take the field's `lock()` guard), and
                      struct literals' field inits (`Mutex.new(..)`).
                      --apply re-checks the result and restores every
                      file if it does not check.
                      With `<file>` omitted, walks every module under the
                      project's `src/` (discovered via `kara.toml`). Dry-run
                      by default; use --apply to write. The dirty-workspace
                      guard refuses --apply on a non-clean tree unless
                      --force is set.
    repl              Launch the interactive REPL. Items (fn/struct/...)
                      accumulate across cells; statement cells run as the
                      body of an implicit `fn main()`. Type :help inside
                      the REPL for the meta-command list. Each cell is
                      checked as `karac check` checks a program and run on
                      the MIR interpreter.
    doc               Render HTML documentation under dist/doc/ from the
                      `///` doc comments attached to each public item.
                      `--std [--out <dir>]` renders the standard library's
                      pages instead (default dist/doc-std/), each with the
                      `import` line that brings its item in.
    clean [--global]  Remove the project-local `dist/` cache. With
                      --global, instead removes the user-wide cache
                      at ~/.kara/cache/.
    cache <sub>       Inspect the global build-artifact cache.
                        info  - print cache root + entry count + bytes
                        key   - derive the cache-key digest for a key
                                tuple (--pkg / --version required)
    install <spec>    Build a binary package and install it into
                      ~/.kara/bin/. Spec accepts `path=...`,
                      `git=...`, or a registry-proxy reference.
                      (Path sources only in 0.8.)
    vendor            Copy resolved dependencies into ./vendor/.
                      Pairs with `karac build --offline`. (Path
                      dependencies only in 0.8.)
    resolve           Print the resolved dependency graph (read-only;
                      does not rewrite kara.lock).
    help              Show this help
    version           Show version

OPTIONS:
    --output=json     Structured JSON output on stdout, for the commands
                      whose `--help` lists it (check, build, run, test,
                      query, explain, cache, ...)
    --output=jsonl    Streaming JSONL output on stdout, likewise
    -h, --help        Print help. After a subcommand (e.g. `karac init
                      --help`), prints help scoped to that subcommand."
    );
}

pub(super) fn has_help_flag(args: &[String]) -> bool {
    args.iter().any(|a| a == "--help" || a == "-h")
}

pub(super) fn print_subcommand_help(subcmd: &str) {
    let text = match subcmd {
        "run" => {
            "\
karac run - Check a .kara program and run it

The program is checked as `karac check` checks it, built to MIR and run
on the JIT (`--interp`: on the MIR interpreter).

USAGE:
    karac run <file.kara> [options]
    karac run <file.kara> [options] -- [program args]
    karac run --example NAME [options]
    karac <file.kara>                  (shorthand)

OPTIONS:
    --                  Everything after this belongs to the PROGRAM, not
                        to karac. `env.args()` then reports
                        [<file.kara>, ...those args] — the same argv a
                        built binary sees, so `karac run` and the binary
                        agree. Without it the program's argv is just the
                        script path.
    --example NAME      Run examples/<NAME>.kara (or examples/<NAME>/src/main.kara)
    --output=json       Structured JSON output on stdout
    --output=jsonl      Streaming JSONL output on stdout
    --interp            Run on the MIR interpreter instead of the JIT
    --manifest=<path>   Override manifest discovery — load the supplied
                        kara.toml instead of walking upward from the
                        script's directory. Mutually exclusive with
                        --no-manifest. Accepts the space-separated
                        `--manifest <path>` form too.
    --no-manifest       Skip manifest discovery entirely (run stdlib-
                        only, ignore any enclosing project's
                        [package].profile and karac-toolchain.toml pin).
                        Mutually exclusive with --manifest.
    --timeout DURATION  Opt-in wall-clock cap on the run. No
                        default — long-running services / daemons /
                        REPLs are legitimate workloads, so a default
                        would silently break real operations. Useful
                        for CI smoke tests, scripted invocations, and
                        ad-hoc `karac run` where forgetting about a
                        runaway costs real laptop battery. On
                        timeout, exits with code 124 (matching GNU
                        timeout(1)). Duration formats: '60' (bare
                        integer = seconds), '500ms', '5m', '1h'.
                        Accepts the `=`-separated `--timeout=60s`
                        form too.
    -h, --help          Print this message

MANIFEST DISCOVERY:
    By default, `karac run path/to/foo.kara` walks upward from
    `dirname(path/to/foo.kara)` looking for kara.toml — the script is
    treated as belonging to the project containing it. The project's
    [package].profile becomes the pipeline's active profile, and any
    karac-toolchain.toml pin along the ancestor chain is enforced.
    Scripts outside any project (no kara.toml found anywhere in the
    ancestor chain) run stdlib-only without comment."
        }
        "check" => {
            "\
karac check - Type-check a .kara file without executing it

USAGE:
    karac check <file.kara> [options]

OPTIONS:
    --output=json           Structured JSON output on stdout
    --output=jsonl          Streaming JSONL output on stdout
    --profiles=<list|all>   Run the full pipeline once per profile and
                            group diagnostics per profile. Comma-separated
                            list (`embedded,kernel`) or `all` for every
                            known profile (default, embedded, kernel).
                            Useful for CI matrices that advertise
                            multi-profile compatibility. Exits non-zero
                            if any profile fails.
    --targets=<list|all>    Run the full pipeline once per named compilation
                            target (native, wasm_wasi; wasm_browser and gpu
                            are Not in 0.8 and refused by name),
                            parameterizing the target-provided resource
                            set each time. Diagnostics are tagged with
                            the producing target; findings identical on
                            every target are reported once as
                            target-agnostic. When the flag is absent,
                            defaults to the discovered manifest's
                            `[build].targets`, and failing that to native
                            plus every target named by a `#[target(...)]`
                            attribute in the file — a gated item is absent
                            under any other target, so its body would
                            otherwise never be checked at all. Mutually
                            exclusive with --profiles. Exits non-zero if
                            any target fails.
    --target=<name|all>     Accepted as the single-target spelling of
                            --targets=, matching `karac build --target=`.
    --concurrency-report    Print a human-readable summary of the auto-par
                            analyzer's per-function parallel groups to
                            stdout alongside the check output. Same shape
                            as `karac build --concurrency-report`.
    -h, --help              Print this message"
        }
        "build" => {
            "\
karac build - Compile a .kara file or the current Kara project

USAGE:
    karac build [<file.kara>] [options]

With a file, compiles that file into `<stem>` (`-o` names another path); a
file of a package with other modules builds the whole package. Without a
file, builds the package in the current directory from `src/main.kara` into
`<root>/dist/native/<package name>` (`dist/wasm/<package name>.wasm` with
`--target=wasm_wasi`). The program is checked as `karac check` checks it,
built to MIR and compiled to native code, at -O2 unless -O or
KARAC_OPT_LEVEL names another level. The flags marked Not in 0.8 below are
refused by name. A library package (`src/lib.kara`) has no `main`: its build
checks it, and the packages that depend on it build it.

OPTIONS:
    --output=json           Structured JSON output on stdout
    --output=jsonl          Streaming JSONL output on stdout
    --concurrency-report    Not in 0.8. Print a human-readable summary of
                            the auto-par analyzer's per-function parallel
                            groups (with the
                            calls in source order, their reads/writes effects,
                            and the analyzer's reason for parallelizing) to
                            stdout alongside the binary build.
    --release               Strip debug-only runtime instrumentation from the
                            binary: contracts (requires / ensures / old /
                            invariant), the `?`-error-return trace and the
                            runtime debug metadata (std.runtime's task and
                            par-block lists; kara.toml's runtime_debug_metadata
                            key in [profile.dev] / [profile.release] overrides
                            it) — all kept in debug builds, stripped in
                            release per design.md. Optimization is already -O2
                            by default (see -O), so --release
                            removes runtime cost rather than turning the
                            optimizer on. Works in both single-file and project
                            mode. Composes (OR) with the KARAC_STRIP_CONTRACTS,
                            KARAC_STRIP_ERROR_TRACE and
                            KARAC_STRIP_DEBUG_METADATA env vars.
    -O0, -O1, -O2, -O3      Optimization level; -O2 is the default.
                            Overrides the KARAC_OPT_LEVEL env var, which
                            takes the same four values (any other is an
                            error).
    --mir                   The default build (accepted so
                            scripts that ask for it keep working).
    --enable-hot-swap       Emit PLT-style indirection for extern-public
                            module symbols so the AOT artifact format stays
                            forward-compatible with a later continuous-
                            PGO + shared-object reload story. Off by default.
                            Incompatible with embedded / kernel profiles.
    --no-proxy              Opt out of the registry proxy at
                            proxy.kara-lang.org (override the URL with the
                            KARAC_REGISTRY_PROXY env var): git and
                            registry dependencies are fetched straight
                            from their source instead of through it.
    --offline               Read every transitive path dependency from
                            `./vendor/<name>/` instead of the manifest-
                            declared path, and refuse any network access.
                            Run `karac vendor` first to populate
                            `./vendor/` from the current resolution.
                            Implies --no-proxy (the redundant note is
                            suppressed). See the OFFLINE section below.
    --target=<name|triple>  Compilation target. A target NAME
                            (native, wasm_wasi; wasm_browser is Not in
                            0.8 and refused by name; gpu is recognized
                            but not standalone-buildable) selects the
                            cross-compile target: `--target=wasm_wasi`
                            emits `<stem>.wasm`, a WASI preview-1
                            command module; `wasm32-wasip1` is the same
                            target. No other wasm triple builds in 0.8.
                            Any other value is a target TRIPLE: the
                            executable is built for it (the linker is
                            KARAC_LINKER, else the triple's GNU cross gcc
                            on PATH, else `clang --target=<triple>`, and
                            the runtime archive is the one built with
                            `cargo rustc -p karac-runtime --release
                            --target <triple> --crate-type staticlib`),
                            and it selects which
                            `[target.<triple>.*]` overlay merges onto
                            the manifest (dependencies, dev-
                            dependencies, profile). Precedence:
                            --target=<triple> > [build].target from the
                            manifest > host triple. Accepts the space-
                            separated form `--target <triple>` too.
                            See the TARGETS section.
    --bindings=<mode>       Not in 0.8. WASM output shape: browser (emit `.js`
                            ES-module glue + `.d.ts` TypeScript
                            declarations next to the `.wasm`),
                            component (a single embedded-WIT Component
                            Model `.wasm` that wasmtime/jco-class hosts
                            run directly; componentized via the
                            external `wasm-tools` binary — install with
                            `cargo install wasm-tools`, pin the exact
                            version via `[toolchain] wasm-tools = <v>`
                            in kara.toml, point KARAC_WASM_TOOLS at a
                            specific binary), or none (raw `.wasm`,
                            no glue).
                            Default is inferred from the target:
                            wasm_browser -> browser, wasm_wasi ->
                            component. Ignored on non-WASM targets.
                            Works in single-file and project mode.
                            Accepts `--bindings <mode>` too.
    --wasm-stack-size=<bytes>
                            The wasm module's linear-memory stack, which
                            bounds how deep a recursion can go (default
                            8388608, 8 MiB; a multiple of 16 from 64 KiB
                            to 1 GiB). Ignored on non-WASM targets.
    --target-cpu=<name>     CPU baseline override for codegen (e.g.
                            `apple-m4`, `x86-64-v3`, `neoverse-v1`).
                            `--target-cpu=help` lists the supported
                            CPUs for the active target; any other
                            unknown name is a hard error carrying that
                            same listing. Precedence: this flag >
                            KARAC_TARGET_CPU env var > `[profile.release]
                            target-cpu` in kara.toml > the per-target
                            default baseline (aarch64-darwin: apple-m1,
                            x86_64: x86-64-v2, aarch64-linux:
                            generic+v8a,+outline-atomics).
                            Widening the baseline narrows the deploy
                            set in exchange for sharper codegen.
                            Accepts `--target-cpu <name>` too.
    --target-features=<list>
                            Feature-string override for codegen — a
                            comma-separated `+feat`/`-feat` list (e.g.
                            `+aes,-sve`) appended after the per-target
                            default features; later entries win, so
                            `-feat` disables a default. Every entry
                            needs its `+`/`-` prefix and must name a
                            feature for the active target — hard error
                            otherwise. `--target-features=help` lists
                            them. Own precedence chain: this flag >
                            KARAC_TARGET_FEATURES env var > `[profile.release]
                            target-features` in kara.toml > defaults.
                            Composes with --target-cpu. Accepts
                            `--target-features <list>` too. On wasm
                            targets `+simd128` is the default (Vector
                            ops lower to v128); `-simd128` opts back
                            down to an MVP-clean scalarized module.
    --features=<list>       Not in 0.8. Build-feature opt-ins (`--features=help` lists
                            them). The set is closed at one:
                            `wasm-threads` — shared-memory multithreading
                            for `--target=wasm_browser`. Emits a SECOND
                            module, `<stem>.threads.wasm` (project mode:
                            `dist/wasm/<pkg>.threads.wasm`), built on the
                            wasm32-wasip1-threads substrate: spawn() /
                            TaskGroup / par {} run on a Web Worker pool
                            over SharedArrayBuffer + atomics, and
                            auto-parallelization is re-enabled. The JS
                            glue picks at load time: threaded when SAB +
                            cross-origin isolation are available (deploy
                            with COOP/COEP headers), otherwise it
                            console.warns and falls back to the
                            sequential module (set `[wasm] fallback =
                            false` in kara.toml to hard-error instead;
                            `[wasm] pool-size` overrides the
                            navigator.hardwareConcurrency default and
                            `[wasm] max-memory-pages` the shared-memory
                            maximum). Requires the threaded runtime
                            archive (libkarac_runtime_wasm_threads.a)
                            and the rustup target wasm32-wasip1-threads.
                            Incompatible with --bindings=component
                            (wasi-threads and the component model do not
                            compose). Accepts `--features <list>` too.
    --monomorphization-budget=warn:N,error:M
                            Not in 0.8. Cap per-generic instantiations. After typecheck
                            (before codegen), any generic instantiated >= N
                            times emits warning[monomorphization-budget];
                            >= M fails the build. Either threshold may be
                            given alone; warn must be <= error. Off by
                            default (opt-in; there are no default thresholds
                            in 0.8). Single-file build only. Inspect the
                            same counts with `karac query monomorphization`.
    -h, --help              Print this message

TARGETS:
    Target names (`native`, `wasm_browser`, `wasm_wasi`, `gpu`)
    select the COMPILATION target: `#[target(...)]`-gated items,
    the per-target provided-resource effect gate (E0411), codegen,
    and the link step all key on it. `--target=wasm_wasi` (or its
    triple, `wasm32-wasip1`) builds a headless WASM module
    (`<stem>.wasm`, runnable under wasmtime / node:wasi). It needs
    the wasm runtime archive (`libkarac_runtime_wasm.a`) and a wasm
    linker (wasm-ld or rust-lld; override with KARAC_WASM_LD).
    `--target=wasm_browser` (the `.js` glue and `.d.ts` declarations
    for browser hosts) is Not in 0.8: `karac build` and `karac
    check` refuse it by name.

    Any other `--target=<triple>` value is built for: the object is
    compiled for the triple, linked with KARAC_LINKER (else the
    triple's GNU cross gcc on PATH, `x86_64-w64-mingw32-gcc` for
    `x86_64-pc-windows-gnu`, else `clang --target=<triple>`) against
    the runtime archive built for it (KARAC_RUNTIME, else
    `<karac>/../lib/<triple>/`, else the workspace's
    `target/<triple>/release/`). A Windows triple gets `<stem>.exe`.
    The triple is also the active target triple for overlay merge. Any `[target.\"<triple>\".dependencies]`,
    `[target.\"<triple>\".dev-dependencies]`, and
    `[target.\"<triple>\".profile]` table that matches the active
    triple is merged into the corresponding base table before dep
    resolution. Overlay entries with the same name as a base entry
    win (most-specific = later). With no `--target=` flag and no
    `[build].target` in the manifest, the host triple is used
    (matching `karac cache key` defaults).

OFFLINE:
    `--offline` redirects every transitive dependency to
    `<project>/vendor/<dep-name>/`. The vendored manifest is the source
    of truth — version mismatches with the declared path don't apply.
    If `./vendor/` does not exist when `--offline` is set on a project
    with declared dependencies, the build halts with
    `error[E_OFFLINE_NO_VENDOR_DIR]` and points the operator at
    `karac vendor`. A vendor directory present but missing one entry
    surfaces `error[E_OFFLINE_VENDOR_ENTRY_MISSING]` naming the
    offending dependency.

    A registry or git dependency is read from that copy too; kara.lock
    keeps the source and pin the online resolution recorded."
        }
        "query" => {
            "\
karac query - Query compiler analysis

USAGE:
    karac query <kind> [flags] <target>
        <target> = <file.kara>.<function>      for per-function kinds
                 = <file.kara>.<Type>.<method> for an impl method
                 = <file.kara>                 whole-program for effects,
                                               concurrency, cost-summary,
                                               attributes, queries,
                                               monomorphization

KINDS:
    effects            Inferred and declared effects. With a bare
                       <file.kara> target, emits the whole-program
                       effect graph: one node per function (effects +
                       source line) plus the `calls` edge list — the
                       Cartographer effect-graph artifact.
    ownership          Parameter modes (own / ref / mut ref)
    concurrency        Parallelization opportunities. With a bare
                       <file.kara> target, emits every analyzed
                       function's parallel bands (the concurrency
                       layer of the effect graph; keys join with
                       `query effects <file.kara>`).
    cost-summary       Whole-file static counts of every silent
                       runtime cost the compiler emitted: RC ops
                       (Rc/Arc), Arc-provider wraps, borrow-flag
                       fields, partition-guard sites, auto-clone
                       insertions. Per design.md § Compiler Query
                       API. 0.8 reports static counts only —
                       runtime attribution is not in 0.8.
    attributes         JSON list of every multi-segment attribute
                       (`#[diagnostic::*]`, `#[karafmt::*]`, etc.).
                       Tool-facing read surface for the
                       tool-namespaced-attribute work. Accepts
                       `--tool=PREFIX` to filter by first-segment
                       match (`--tool=karafmt` returns every
                       `#[karafmt::*]` occurrence).
    queries            Compiler queries channel — JSON envelope
                       collating every pipeline-phase-emitted
                       `CompilerQuery`. 0.8 ships an empty array
                       while the catalogue is being populated; the
                       command surface is stable so external
                       tooling can integrate now. See design.md
                       § Specification Layers > Compiler Queries.
    monomorphization   Per-generic instantiation table — one entry
                       per generic function with its distinct
                       `(T1..Tk)` tuples plus the first call site
                       that produced each. Surfaces the cost named
                       in design.md § Effect Polymorphism > Cost
                       Properties. 0.8 reports type tuples; the
                       per-instance `effects` slot is reserved and
                       always empty in 0.8.
    affected-by        Call-graph reach query. Target forms:
                         <file.kara>                whole-file seed
                         <file.kara>:<line>         single line seed
                         <file.kara>:<lo>-<hi>      inclusive range
                         <file.kara>:<fn|Type.fn>   single fn seed
                       Emits one JSONL record with `callers`,
                       `callees`, and reaching `tests` arrays. See
                       design.md § Compiler query API.

OPTIONS:
    --tool=PREFIX                 attributes only: first-segment match filter
    --tests-only                  affected-by only: emit just the `tests` array
    --direction=callers|callees|all
                                  affected-by only (default `all`):
                                  `callers` suppresses callees,
                                  `callees` suppresses callers + tests.
    -h, --help                    Print this message"
        }
        "fmt" => {
            "\
karac fmt - Format Kara source in canonical form

USAGE:
    karac fmt                  Format every .kara file under the package's src/ in place
    karac fmt <dir>            Format every .kara file under <dir> in place
    karac fmt <file.kara>      Print the formatted file to stdout

OPTIONS:
    --check            Write nothing; list each file that would change and
                       exit 1 if any would
    --write            Format a named file in place instead of printing it
    -h, --help         Print this message"
        }
        "debug" => {
            "\
karac debug - Render a panic record

USAGE:
    karac debug <record.json> [--output=json|text]
    karac debug -                       (read the record from stdin)

DETAILS:
    Reads a panic record (docs/design.md § 17 Panic record) and renders it
    for a human: the panic's kind, message and location. The record is what
    `karac run --output=json` prints for a run that panicked (its first
    `runtime_errors` entry is used), or that entry on its own:
        karac run --output=json app.kara | karac debug -
    A program writes no crash file. The richer report shape of
    docs/design.md § 4 (logical stack, provider stack, parallel context) is
    rendered too when a record carries those fields.

OPTIONS:
    --output=text      Human-readable report (default; TTY-aware colour,
                       honours NO_COLOR).
    --output=json      Re-emit the structured JSON, pretty-printed.
    -h, --help         Print this message"
        }
        "fix" => {
            "\
karac fix - Apply machine-applicable suggestions to a .kara file

USAGE:
    karac fix <file.kara> [--dry-run] [-W NAME]...

DETAILS:
    Runs the full single-file pipeline (resolve → typecheck → lower →
    ownership → ...) and applies every diagnostic that carries a precise
    byte-range replacement: the diagnostics `karac check` reports with
    the same lint flags, and no others. The style lints
    (`counter_while_loop`, `manual_compound_assign`, `needless_return`,
    `redundant_literal_method`, `redundant_ref_param`,
    `qualified_prelude_variant`, `unused_variable`) are off in both until
    `-W NAME`, `#[warn(NAME)]` or a `[lints]` entry turns one on.
    Coverage today:
      - Parser: Rust spellings rewritten to Kāra's (`::` paths, `&&` /
        `||` / `!`, macros such as `println!` and `vec![..]`, `<..>`
        generics, `Box`, `{x:?}`, a nested `fn`).
      - Resolver: `did you mean` corrections on undefined names /
        undefined types / unknown imports / unknown items.
      - Typechecker: `did you mean` on an unknown method, and rewrites
        such as `.to_string()` for a kept `Str` view.
      - Ownership: `let mut` for a written binding, `mut ref` for a
        written parameter, `shared enum` for a recursive enum.
    A fix can expose the next diagnostic, so `karac fix` runs pass after
    pass (at most 10) until one applies nothing; `--dry-run` shows the
    first pass only.
    Each `TextEdit { offset, length, replacement }` is applied in
    reverse byte-offset order so earlier edits don't invalidate later
    offsets. Other diagnostic kinds carry descriptive (sentence)
    suggestions and are NOT auto-applied; they remain visible through
    `karac check`.

OPTIONS:
    -n, --dry-run      Print the would-be rewrites instead of writing
                       them to disk. Each line shows
                       `<file>:<line>:<col>: \\`old\\` -> \\`new\\``.
    -A/-W/-D/-F NAME   Set a lint's level, as `karac check` takes it.
    -h, --help         Print this message"
        }
        "migrate" => {
            "\
karac migrate - Preemptive type migration tool

USAGE:
    karac migrate shared-to-par <Type> [<file.kara>] [--apply] [--force] [--no-atomic]

DETAILS:
    Rewrites a `shared struct <Type>` definition to `sync struct <Type>`,
    wrapping each bare `mut` field in an atomic wrapper:
      - Keyword rename:    `shared struct Foo` → `sync struct Foo`
      - Mut keyword strip: `mut field: T`     → `field: T`
      - Field type wrap:   `field: T`         → `field: Atomic[T]` / `Mutex[T]`
    Same edit emitter the `E_CONCURRENT_SHARED_STRUCT` fix-diff path
    uses (`karac fix` against a fired diagnostic), but invoked
    preemptively against the type definition rather than at first
    concurrent access.

    In project-mode the L215c Atomic[T] heuristic runs by default: a mut
    field whose type is in the lock-free Copy set (`i32`, `i64`, `u32`,
    `u64`, `usize`, `isize`, `bool`) and whose every observed workspace
    write is a bare `=` assignment is wrapped as `Atomic[T]`; everything
    else stays `Mutex[T]`. Pass `--no-atomic` to wrap every mut field as
    `Mutex[T]` instead. Single-file mode is always all-Mutex (no
    workspace visibility for the classifier).

    Consumer sites are rewritten to match the wrapper. A `Mutex[T]`
    field's assign, compound-assign or method call becomes a block that
    holds the guard (`{ let n_guard = c.n.lock(); *n_guard.value += 1; }`),
    and a read takes it for the read; struct literals initialize the
    field with `Mutex.new(..)`. `Atomic[T]` fields get `.store(v)` for
    writes, `.load()` for reads and `Atomic.new(..)` in literals.
    Annotated bindings (`let c: Counter = ...`) fire from parse-only data;
    inferred bindings (`let c = make_counter()`) require the package to
    typecheck. `--apply` re-checks the result: when a file that checked
    before no longer does, every file is put back and the command fails.

    Pass `<file.kara>` to migrate a single file. Omit it to run in
    project-mode: the tool discovers the project root via `kara.toml`
    and walks every `.kara` module under `src/`. Exactly one walked
    module must contain `shared struct <Type>`.

    Defaults to dry-run mode: prints each edit's offset, original text,
    and replacement to stdout in source order. `--apply` writes the
    rewrite back to disk. In `--apply` mode the workspace dirty-check
    refuses to run when `git status --porcelain` reports any
    modifications, unless `--force` is passed.

OPTIONS:
    --apply        Write the rewrite back to disk (default: dry-run).
    --force        Bypass the workspace dirty-check guard. Only honored
                   in `--apply` mode (dry-run never writes).
    --no-atomic    Opt out of the L215c Atomic[T] heuristic (on by
                   default in project-mode) and wrap every mut field as
                   `Mutex[T]` with lock-block consumer wraps. `--atomic`
                   is still accepted as an explicit (now redundant)
                   opt-in. No effect in single-file mode, which is
                   always all-Mutex.
    -h, --help     Print this message

EXAMPLES:
    karac migrate shared-to-par Counter
        # project-mode dry-run — walk every module under ./src/
        # (Atomic[T] heuristic on by default)
    karac migrate shared-to-par Counter src/main.kara
        # single-file dry-run (always all-Mutex)
    karac migrate shared-to-par Counter --apply --force
        # project-mode write, even with uncommitted changes
    karac migrate shared-to-par Counter --no-atomic --apply
        # project-mode write, all fields wrapped as Mutex[T]"
        }
        "init" => {
            "\
karac init - Scaffold a new Kara project

USAGE:
    karac init [<name>] [--bin | --lib | --backend | --cli] [--force]

ARGS:
    <name>    When provided, creates `./<name>/` and scaffolds there.
              Must match `[a-z][a-z0-9_]*` and not be a reserved keyword;
              the same string is used as the package name. When omitted,
              scaffolds into the current directory and derives the package
              name from the directory basename.

FLAGS:
    --bin              Binary project (default): writes `src/main.kara`
                       with a `Hello, world!` entry point.
    --lib              Library project: writes `src/lib.kara` with a
                       sample `pub fn add`.
    --backend          Backend HTTP server skeleton: writes `src/main.kara`
                       with a `std.http` server on 127.0.0.1:8080, a
                       `/health` endpoint, and manual path-dispatch.
                       Equivalent to `karac new <name> --backend`.
    --cli              Command-line tool skeleton: writes `src/main.kara`
                       counting a file's lines, words and bytes, with a test
                       against an in-memory `FileSystem` provider.
                       Equivalent to `karac new <name> --cli`.
    --force            In the current-directory form, overwrite an existing
                       `kara.toml`, `src/main.kara`, or `src/lib.kara`.
                       `.gitignore` is never overwritten. Has no effect
                       with the positional form (`karac init <name>`
                       always targets a fresh directory).
    -h, --help         Print this message

EXAMPLES:
    karac init                Scaffold a binary project in the current dir
    karac init my_app         Create ./my_app/ as a binary project
    karac init my_lib --lib   Create ./my_lib/ as a library project"
        }
        "new" => {
            "\
karac new - Create a new Kara project in `./<name>/`

USAGE:
    karac new <name> [--backend | --lib | --cli] [--force]

ARGS:
    <name>    Project name (required). Creates `./<name>/` and scaffolds
              into it. Must match `[a-z][a-z0-9_]*` and not be a reserved
              keyword. The same string is used as the package name.

FLAGS:
    --backend          Backend HTTP server skeleton (default): `src/main.kara`
                       binds `std.http`'s `Server.serve` on 127.0.0.1:8080,
                       dispatches manually on `req.path()`, ships a
                       `/health` endpoint.
    --lib              Library project: `src/lib.kara` with a sample
                       `pub fn add`.
    --cli              Command-line tool: `src/main.kara` reads the file
                       its first argument names and counts its lines,
                       words and bytes; `src/main_test.kara` tests it
                       against an in-memory `FileSystem` provider.
    --data             Reserved for a data-pipeline scaffold (consumer,
                       processor, sink). Not in this release: it reports
                       so and exits 1.
    --force            No effect for `karac new` — the positional `<name>`
                       form always targets a fresh directory. Flag accepted
                       for shape compatibility with `karac init`.
    -h, --help         Print this message

EXAMPLES:
    karac new my_api              Create ./my_api/ with the backend skeleton
    karac new my_lib --lib        Create ./my_lib/ as a library
    karac new my_cli --cli        Create ./my_cli/ as a CLI tool

NOTES:
    `karac new` is to `karac init` what `cargo new` is to `cargo init`:
    `new` creates a fresh directory, `init` initializes the current one.
    Both share the same scaffolder; the only differences are the default
    template and the positional-name requirement."
        }
        "repl" => {
            "\
karac repl - Launch the interactive REPL

Each cell's program is checked as `karac check` checks a program and run on
the MIR interpreter. A later cell starts from the values the earlier ones
left, so it sees what they did to a binding; what they printed is not
printed again. A cell ending in a bare expression shows its value as `dbg`
does. Type :help inside the REPL for its commands.

USAGE:
    karac repl [--auto-clone] [--interp]

FLAGS:
    --auto-clone   Where an earlier cell moved a binding that a later cell
                   uses, clone it at the move instead of refusing the later
                   cell, with a perf[auto-clone-in-repl] note. :save writes
                   the inserted clones.
    --interp       Accepted for compatibility: cells always run on the MIR
                   interpreter.
    -h, --help     Print this message"
        }
        "test" => {
            "\
karac test - Run the project's tests

USAGE:
    karac test [<filter>] [--all] [--interp] [--output=jsonl]

The package is checked as `karac check` checks it, built to MIR, and
every case is a run of its own on the JIT (or the MIR interpreter under
`--interp`), with a fresh provider for each `#[with_provider]` fixture.

ARGS:
    <filter>   Optional substring matched against each test case's
               name — the string literal between `test` and `{` in a
               `test \"case name\" { body }` declaration. Only cases
               whose name contains this substring run; the others are
               silently dropped (they do not appear as `test_skip`).

OPTIONS:
    --all      Promote skipped tests to failures. By default, tests
               gated by `#[test(requires: [...])]` are skipped silently
               when their resources are unavailable. With `--all`, the
               runner emits `test_fail` for them instead and the
               process exits non-zero. Use in CI when every required
               service must be live.
    --interp   Execute tests on the MIR interpreter instead of the JIT.
               Equivalent to `KARAC_TEST_JIT=0`; the flag wins over the
               env var. No effect on a build without the `llvm` feature.
    --output=jsonl
               The output, one JSON event per line on stdout, which is
               the default and the only output (`--output=json` is the
               same). A failing case's panic is in its `test_fail`.

OUTPUT:
    JSONL on stdout, one event per line. Event types: `run_start`,
    `test_pass`, `test_fail`, `test_skip`, `test_timeout`, `summary`.
    See `docs/design.md § 14 Testing › Runner output` for the full
    schema and forward-compatibility rules.

TIME LIMIT:
    Each case is killed after `#[test(timeout_seconds: N)]`, else
    `kara.toml`'s `[test] timeout_seconds`, else
    `KARAC_TEST_TIMEOUT_SECS`, else 30 seconds, and reported by a
    `test_timeout` event, which counts as a failure.

RESOURCE PROBES:
    For each resource in a test's `requires` list, the runner checks
    (in order):
      1. `[test.resources]` shell command in `kara.toml` — available iff
         the command exits 0.
      2. Env var `KARA_RESOURCE_<UPPER_DOTTED_PATH>` (with `.` → `_`).
         Available iff the variable is set and non-empty.

EXIT CODE:
    0 if every test passed or was skipped. Non-zero if any `test_fail`
    or `test_timeout` was emitted (under `--all`, an unmet `requires` is
    a `test_fail`)."
        }
        "cache" => {
            "\
karac cache - Inspect the global build-artifact cache

USAGE:
    karac cache info [--output=json|jsonl]
    karac cache key --pkg NAME --version V [--edition E] [--profile P]
                    [--target-triple T] [--compiler-version C]
                    [--output=json|jsonl]

SUB-MODES:
    info    Print the cache root, populated entry count, and total bytes.
            Useful for eyeballing how much disk the cache currently holds.
    key     Derive and print the cache-key digest for the given five-tuple
            (compiler-version, package-version, edition, profile, target-triple)
            plus the package name. `--pkg` and `--version` are required;
            other axes fall back to the active toolchain (compiler version
            from this karac binary, host target triple, edition `2026`,
            profile `default`). Useful for CI to verify expected keys
            without populating the cache first.

OPTIONS (cache info):
    --output=json    JSON envelope on stdout: {\"status\":\"ok\",\"command\":
                     \"cache_info\",\"root\":...,\"entries\":...,\"bytes\":...}
    --output=jsonl   Emits one `cache_info` event with the same fields.
    -h, --help       Print this message.

OPTIONS (cache key):
    --pkg=NAME              Package name (required).
    --version=V             Package version (required).
    --edition=E             Edition slot in the key (default `2026`).
    --profile=P             Profile slot (default `default`).
    --target-triple=T       Target triple slot (default = active host).
    --compiler-version=C    Compiler-version slot (default = active karac).
    --output=json|jsonl     Structured output as above.
    -h, --help              Print this message.

CACHE ROOT:
    Resolved from $KARAC_BUILD_CACHE_ROOT if set (non-empty); else
    ~/.kara/cache/build/. Eviction via `karac clean --global` (which
    targets the umbrella ~/.kara/cache/ root). This subcommand never
    mutates the cache.

NOTE:
    Today's compiler does whole-program codegen — no per-dep artifacts
    are written to this cache yet. The subcommand surfaces the typed
    cache protocol so tooling can integrate against it from day one."
        }
        "clean" => {
            "\
karac clean - Remove build artifact caches

USAGE:
    karac clean              Remove the project-local `dist/` directory.
    karac clean --global     Remove the user-wide cache at `~/.kara/cache/`.

Bare form deletes ./dist (project artifacts, intermediate IR, link output).
--global form deletes the shared dependency cache that backs cross-project
artifact reuse per `design.md § Package System > Build artifact cache`.
Both forms are idempotent — a missing directory is reported and treated
as success."
        }
        "install" => {
            "\
karac install - Build and install a binary package into ~/.kara/bin/

USAGE:
    karac install <bin-spec>

The <bin-spec> mirrors the manifest dependency-entry vocabulary in a
CLI-friendly key=value form:
    path=<filesystem-path>      Build from a local source directory.
                                  e.g. `karac install path=./tools/my_tool`
    git=<url>                   Build from a git repository (default branch).
                                  e.g. `karac install git=https://example.com/my_tool.git`
    <name>                      Registry-proxy reference — latest compatible.
                                  e.g. `karac install my_tool`
    <name>@<version>            Pinned registry-proxy reference. <version>
                                  accepts the same comparator syntax as a
                                  manifest dependency entry (`1.2`, `^1.0`,
                                  `=1.2.3`, `>=1.0, <1.5`).
                                  e.g. `karac install my_tool@^1.0`

NAMES:
    Package names follow the manifest / scaffolder convention:
    `[a-z][a-z0-9_]*` — lowercase identifiers, no hyphens. Hyphenated or
    mixed-case input produces an `E_INSTALL_INVALID_NAME` diagnostic with
    a snake_case suggestion when one applies.

INSTALL ROOT:
    `<HOME>/.kara/bin/` by default. Override via `KARAC_INSTALL_ROOT`
    (whitespace-only values ignored — same precedence rule the build
    cache uses for `KARAC_BUILD_CACHE_ROOT`). The directory is created
    on first install.

0.8 status:
    Path sources (`path=...`) are fully wired — the project is built
    through the existing pipeline (dep resolution, MSRV check, codegen,
    link) and the produced executable is copied into the install root.
    Git / registry sources surface a forward-compat
    `E_INSTALL_GIT_UNSUPPORTED` / `E_INSTALL_REGISTRY_UNSUPPORTED`
    diagnostic; they are not in 0.8."
        }
        "explain" => {
            "\
karac explain - Explain a diagnostic code, class or concept, or an item

USAGE:
    karac explain <NAME>                 (taxonomy detected from the name)
    karac explain --code=E0200
    karac explain --class=TYPE_MISMATCH
    karac explain --concept=closures
    karac explain redundant_clone        (a lint, by its `lint_name`)
    karac explain ownership/move-semantics   (a diagnostic's `concept` id)
    karac explain src/order.kara.process     (an item: <file>.<function>)

An item reports the function's effects, each with the chain of calls
that gives it (the last step is where the effect happens, or the `with`
clause that declares it), its `with` clause, and each parameter's
declared mode beside the weakest mode its body needs. A method is
`<file>.Type.method`.

A bare NAME is classified by shape, so the token a diagnostic gives you
can be pasted straight in:

    E0200 / W0244      a diagnostic code — the `code` field of a
                       `karac check --output=json` record
    TYPE_MISMATCH      a diagnostic class — the `class` field of the
                       same record (UPPER_SNAKE)
    closures           a concept page (lower-case, may contain `-`)
    redundant_clone    a lint — the `lint_name` field of the same record
    ownership/move-semantics
                       a concept id — the `concept` field of the same
                       record: the spec sections and the codes that
                       carry it
    a.kara.top         an item of a source file

CODES:
    Every code the compiler mints is catalogued: parse E00xx, resolve
    E01xx, typecheck E02xx / W02xx, typecheck lints W03xx / E03xx (one
    per lint), effect E04xx, ownership E05xx / N05xx, provider-escape
    E0600, target / GPU E08xx, and the symbolic codes such as
    E_SLICE_BORROW_CONFLICT. Each lookup reports the emitting phase, the
    compiler's error-kind name, and the diagnostic class where one is
    assigned. A record's `parent_code`, when it has one, is the shared
    code it was filed under before it got its own, and explains too.

LINTS:
    A lint name (`redundant_clone`, `lossless_cast`) explains the lint:
    what it flags, its default level, and its own code where it has one.
    It is the `lint_name` field of a `karac check --output=json` record.

CONCEPTS:
    closures           Closure capture-mode inference (Rule 2),
                       the explicit own / ref / mut ref prefixes
                       (Rule 2½), the K2 conflict table with the
                       exact diagnostic-redirect wording the
                       ownership checker emits, outer-scope routing
                       for own-captured roots, and the
                       `karac query ownership <fn>` inspection
                       surface for per-function inferred capture
                       modes.
    operators          The operator-to-trait desugaring table, which
                       types implement which operator trait, and the
                       four rejections that account for nearly every
                       failed operator call — with the exact
                       diagnostic wording for each and the fix.
    module-state       Module-level `let` / `let mut`: the
                       compile-time initializer rule and its error
                       codes, the synthetic per-binding effect
                       resource, why a `let mut` cannot be written
                       from inside `par { }`, the full alternatives
                       menu the `module_mut_binding` lint offers
                       (context struct, Atomic, Mutex,
                       `#[thread_local]`, LazyLock, OnceLock), and
                       per-profile gating.
    stable-hash        Why a `Hash` digest is not stable across runs
                       (per-process random key), the four use cases
                       that need one anyway, and the
                       `StableHash.siphash24(bytes, k0, k1)` escape
                       hatch — plus the two near-misses
                       (`KARAC_HASH_SEED`, `FxBuildHasher`) and what
                       design.md names that does not exist yet.

OPTIONS:
    --format=text|json Output shape. `text` (default) is human prose;
                       `json` is the machine-consumable record.
    -h, --help         Print this message

SEE ALSO:
    karac check --output=json <file>
                       Structured diagnostics — each record's `code`
                       and `class` fields feed straight into this
                       command.
    karac query ownership <file>.<function>
                       Per-function JSON of inferred parameter modes
                       and per-closure capture modes against a real
                       source file."
        }
        "catalog" => {
            "\
karac catalog - Emit the file's public API surface as JSONL

USAGE:
    karac catalog <file.kara>

Walks the parsed program and prints one JSON record per exported item on
its own line (`fn`, `struct`, `enum`, `trait`, `const`, `type_alias`,
`distinct_type`, `effect_resource`, `extern_fn`, plus `impl_method` rows
for `pub` methods inside `impl` blocks). Each record carries the item's
signature shape: generics with bounds, parameters with modes and types,
return type, declared effect row, refinement constraints, and source
span. Public-surface only — non-`pub` items are skipped because their
inferred reported-tier effect rows are not stable enough to index.

DOWNSTREAM CONSUMERS:
    LLM agents, IDE plugins, doc generators that need a machine-readable
    view of the project's exported API surface.

OPTIONS:
    -h, --help         Print this message"
        }
        "vendor" => {
            "\
karac vendor - Copy resolved dependencies into ./vendor/

USAGE:
    karac vendor [options]

Air-gap workflow for regulated environments and offline CI. Pairs with
`karac build --offline`, which reads dependencies only from ./vendor/
and refuses any network access.

OPTIONS:
    --no-proxy        Fetch registry dependencies straight from the
                      upstream registry instead of through the proxy.
    -h, --help        Print this message

Dependencies resolve as `karac build` resolves them, honoring kara.lock:
a path dependency is copied verbatim, a git one from its checkout
(without .git), and a registry one from its extracted package."
        }
        "update" => {
            "\
karac update - Re-resolve dependencies and rewrite kara.lock

USAGE:
    karac update [<pkg>] [options]

OPTIONS:
    --output=json     Structured JSON output on stdout
    --output=jsonl    Streaming JSONL output on stdout
    --no-proxy        Fetch registry dependencies straight from the
                      upstream registry instead of through the proxy.
    -h, --help        Print this message

Bare form refreshes every locked package; surgical form targets one
package by name.

Dependencies are fetched as `karac build` fetches them, but without the
kara.lock pins: a git dependency is locked at the commit its ref names
now, a registry one at the newest version its requirement allows. Both
forms re-derive the whole lockfile."
        }
        "resolve" => {
            "\
karac resolve - Print the resolved dependency graph (read-only)

USAGE:
    karac resolve [options]

Runs the same resolver + fetch path as `karac build` and prints each
resolved package with its pinned version, source, and the parents that
declared it — a debugging view of the dependency graph. Unlike
`karac update`, it does NOT rewrite kara.lock.

OPTIONS:
    --output=json     Structured JSON output on stdout
    --output=jsonl    Streaming JSONL output on stdout
    --offline         Resolve against ./vendor/ only (no network)
    --no-proxy        Bypass the registry proxy; fetch registry deps
                      direct-from-source when an upstream is configured
    -h, --help        Print this message"
        }
        "doc" => {
            "\
karac doc - Render HTML documentation from doc comments

USAGE:
    karac doc [options]

Renders HTML documentation under dist/doc/ from the `///` doc
comments attached to each public item.

OPTIONS:
    --std             Render the standard library's pages instead
                      (default dist/doc-std/)
    --out <dir>       Output directory for --std
    -h, --help        Print this message"
        }
        "lint" => {
            "\
karac lint - List every lint and its default level

USAGE:
    karac lint --list [options]

OPTIONS:
    --list            List every lint with its default level and
                      what it reports
    --output=json     Emit the registry as JSON
    -h, --help        Print this message"
        }
        "help" => {
            "\
karac help - Print help for karac or one command

USAGE:
    karac help [command]

With no command, prints the general help. With a command name,
prints that command's scoped help; an unknown topic errors and
names the likely command."
        }
        "version" => {
            "\
karac version - Print the karac version

USAGE:
    karac version
    karac --version"
        }
        _ => {
            print_help();
            return;
        }
    };
    println!("{text}");
}
