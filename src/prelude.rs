//! Single source of truth for the prelude — names that are in scope in
//! every Kāra source file without an explicit `import`.
//!
//! ## CR-24 slice 8: auto-injection mechanism
//!
//! Per `docs/design.md § Module System › Prelude`, the long-term design
//! puts stdlib types and traits in real Kāra source under `runtime/stdlib/`
//! and auto-imports them via a synthetic `import std.prelude.*;` at the top
//! of every user module. CR-24 lands only the *mechanism*:
//!
//!   1. The prelude lives at the canonical module path [`PRELUDE_PATH_SEGMENTS`]
//!      (`std.prelude`) in the program tree.
//!   2. A synthetic [`Module`] with stub [`Item`]s for every prelude name is
//!      injected into the [`ProgramTree`] by [`build_program_tree`], so
//!      cross-module resolution recognises `import std.prelude.X;` without
//!      `E0112 UnknownModule`.
//!   3. The same names are still registered directly in the resolver's global
//!      scope and the typechecker's type environment — `register_builtin_types`
//!      remains the *placeholder* implementation that backs the synthetic
//!      module's stub items. Direct registration provides the name visibility
//!      that design.md describes as a synthetic `import std.prelude.*;` at
//!      each module's top. The wildcard FORM itself now exists
//!      (B-2026-08-20-18 — `module::expand_wildcard_imports`), so routing the
//!      prelude through the real import machinery is no longer blocked on it;
//!      that is simply a separate change, and the two paths agree on the name
//!      set today because both read the lists below.
//!
//! Real stdlib materialisation (replacing `register_builtin_types` with
//! `runtime/stdlib/*.kara` source baked into the compiler) is a follow-up CR
//! tracked in `docs/implementation_checklist/`.
//!
//! [`Module`]: crate::module::Module
//! [`ProgramTree`]: crate::module::ProgramTree
//! [`build_program_tree`]: crate::module::build_program_tree
//! [`Item`]: crate::ast::Item

use crate::ast::{
    Block, Deprecation, Function, GenericParam, GenericParams, ImportItem, Item, Program,
    StructDef, TraitDef, TypeKind, Unstable, Variance, Visibility,
};
use crate::token::Span;
use std::collections::HashMap;
use std::sync::LazyLock;

/// Canonical path of the synthetic prelude module: `std.prelude`. Stored as
/// `&'static str` segments here; callers that need an owned `Vec<String>`
/// (e.g. for [`crate::module::ModuleGraph::lookup`]) build one via
/// [`prelude_path`].
pub const PRELUDE_PATH_SEGMENTS: &[&str] = &["std", "prelude"];

/// Owned `Vec<String>` form of [`PRELUDE_PATH_SEGMENTS`].
pub fn prelude_path() -> Vec<String> {
    PRELUDE_PATH_SEGMENTS
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// Primitive type names that the lexer / parser already accept as keywords
/// or identifier-keywords. Registered in scope 0 so unqualified use resolves
/// without an import. Several pieces of the compiler still inline narrower
/// subsets for their own purposes (numeric widths, etc.); this list is the
/// canonical surface every module sees.
pub const PRELUDE_PRIMITIVES: &[&str] = &[
    "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize", "f16",
    "bf16", "f32", "f64", "bool", "char", "String",
];

/// Names the legacy library baked in that v1 does not have: the
/// `Base64` / `Hex` / `Url` namespaces are `std.encoding`'s free functions,
/// and `Stats`, `Column`, `DataFrame`, `LazyExpr`, `LazyFrame`, `LazyGroupBy`
/// and `Tensor` come with the post-v1 `kara-data` package (docs/library/README.md, data.md). A
/// program's own type of one of these names shadows nothing it could use.
pub const REMOVED_LIBRARY_TYPES: &[&str] = &[
    "Base64",
    "Hex",
    "Url",
    "Stats",
    "Column",
    "DataFrame",
    "LazyExpr",
    "Tensor",
    // The rest of the data track (the review's prelude ruling, 2026-11-26).
    "LazyFrame",
    "LazyGroupBy",
];

/// Stdlib type names visible without import. These are the placeholder
/// targets that `register_builtin_types` (typechecker.rs) backs with real
/// type-environment entries today; the follow-up stdlib-materialisation CR
/// will replace the shim with parsed Kāra source.
pub const PRELUDE_TYPES: &[&str] = &[
    "Option",
    "Result",
    "Vec",
    "VecDeque",
    "Array",
    "Vector",
    "Slice",
    "Map",
    "Set",
    "Entry",
    "Never",
    "StringSlice",
    // `Str`, the spec's name for `StringSlice` (docs/library/strings.md).
    "Str",
    "F32",
    "F64",
    "F16",
    "Bf16",
    "Atomic",
    "Mutex",
    // `GpuBuffer[S]` — a handle to a device-resident SoA buffer produced by
    // `gpu.upload` (design.md § Resident GPU buffers). Prelude-visible so it
    // can be WRITTEN: as a struct field, a parameter, a return type. Before
    // this it existed only as the type `gpu.upload` inferred, which made a
    // buffer un-storable — it could live in a local binding and nowhere else.
    "GpuBuffer",
    // `VolatileCell[T: Copy]` — the ergonomic typed wrapper over a single MMIO
    // register (`runtime/stdlib/volatile_cell.kara`). Prelude-visible like its
    // sibling hardware/concurrency primitives; its `.read()` / `.write(v)`
    // lower to the `volatile_read` / `volatile_write` prelude intrinsics.
    // Deferred in 0.8: a call of `VolatileCell.new` is refused, naming
    // deferred.md § Volatile Memory Access (MMIO) (review ruling 2026-11-26).
    "VolatileCell",
    // `CriticalSectionGuard` — RAII guard returned by `critical_section.acquire()`
    // (`runtime/stdlib/critical_section.kara`); its Drop re-enables interrupts.
    // Prelude-visible like its sibling hardware primitives.
    "CriticalSectionGuard",
    // The two hasher SELECTORS for `Map[K, V, H]` / `Set[T, H]`
    // (`runtime/stdlib/hash.kara`). design.md § `Hash` and `Hasher` spells
    // `Map[K, V, FxBuildHasher]` bare in its own prose, so both names have to
    // resolve without an import — the parameter is written inline in a type
    // annotation, where an import would be pure ceremony.
    "SipHash13BuildHasher",
    "FxBuildHasher",
    // `KeyByteSink` — the sink a user `impl Hash` writes into when a container
    // hashes one of its keys (B-2026-08-26-10). Prelude-visible because the
    // `karac_hash_bytes_of_<T>` wrapper `desugar.rs` synthesizes names it in
    // ordinary source, and that source goes through name resolution like any
    // other. User code has no reason to name it.
    "KeyByteSink",
    "Ordering",
    "MemoryOrdering",
    // `NormalizationForm` — the `form` selector for `String.normalize(form)`
    // (design.md § Strings, Equality). Prelude-visible like `MemoryOrdering`,
    // since every call site names a variant and the spec's spelling is the bare
    // `s.normalize(Nfc)`.
    "NormalizationForm",
    "IoError",
    // `SeekFrom` — the `whence` selector for `File.seek` (B-2026-08-10-3).
    // Prelude-visible like `IoError`, since every `seek` call site names a
    // variant and would otherwise need an import for a three-value enum.
    "SeekFrom",
    "VarError",
    // The provider traits of `Env`, `Clock` and `RandomSource`
    // (core-semantics §14.7), which a test double implements to be bound
    // with `with_provider`. In `runtime/stdlib/io.kara`.
    "EnvProvider",
    "ClockProvider",
    "RandomProvider",
    // The standard streams' provider traits (core-semantics §14.10).
    "StdoutProvider",
    "StderrProvider",
    "StdinProvider",
    // `FileSystem`'s (§14.11).
    "FileSystemProvider",
    "AllocError",
    // `AnyError` (design.md §10), beside `Error` in PRELUDE_TRAITS.
    "AnyError",
    // `DiscriminantError` — the `Err` payload of the auto-generated
    // `TryFrom[intN]` on a C-like `#[repr(intN)]` enum (design.md § Enum
    // Discriminant Runtime Surface, B-2026-08-21-26). Scope-0 so
    // `match UsbClass.try_from(raw)` resolves without an import, peer to
    // `AllocError`. Stdlib enum in `runtime/stdlib/discriminant_error.kara`.
    "DiscriminantError",
    "Utf8Error",
    // `NulError` — returned by `String.to_cstring(ref self)` (design.md §
    // C-String Literals). Stdlib enum in `runtime/stdlib/nul_error.kara`;
    // scope-0 so the `Result[CString, NulError]` return resolves without an
    // import, peer to `Utf8Error`.
    "NulError",
    // Phase-8 entry-point contract Slice B (2026-06-13): `ExitCode`
    // newtype — `distinct type ExitCode = i32`, one of the three legal
    // `main()` return types (design.md § Entry Point). Scope-0 so
    // `main() -> ExitCode` / `ExitCode.SUCCESS` / `ExitCode.from(c)`
    // resolve without an import. See `runtime/stdlib/exitcode.kara`.
    "ExitCode",
    "SortedSet",
    "SortedMap",
    // `PriorityQueue[T: Ord]` — `Vec[T]`-backed binary heap (phase-11
    // general-purpose collections). Scope-0 like its `SortedSet`/`SortedMap`
    // collection peers. UNLIKE them it is not a `#[compiler_builtin]` stub:
    // `runtime/stdlib/priority_queue.kara` carries real Kāra bodies, compiled
    // through the baked-stdlib path.
    "PriorityQueue",
    "Channel",
    "Sender",
    "Receiver",
    // B-2026-08-22-21 — `try_send`'s error type, `SendError[T]`, defined as a
    // generic enum in `runtime/stdlib/channel.kara`. Scope-0 so the `Err` arm
    // of a `try_send` match resolves without an import, like `IoError`.
    "SendError",
    "Stats",
    "Regex",
    "RegexError",
    "Match",
    "Client",
    "Response",
    "HttpError",
    // Phase-8 line 24 — chained-builder request descriptor for
    // `c.request(...).header(...).body(...).timeout(...).send()`.
    // Opaque `{ handle: i64 }` wrapping a runtime-side `HTTP_BUILDERS`
    // entry; see `runtime/stdlib/http.kara`.
    "RequestBuilder",
    // Slice B (2026-05-09): minimal `std.http` server surface.
    // `Server` hosts the `serve_static` entry that v1's smoke test uses;
    // `Request` is the forward-compat opaque marker for the future
    // handler-dispatch path.
    "Server",
    "Request",
    // Phase 6 line 17 — `TcpListener` + `TcpStream` stdlib types,
    // composing through the `karac_park_on_fd` parking primitive.
    // Surface: `TcpListener.bind` / `.accept` (slice 8), and
    // `TcpStream.read` / `.write` (slice 9). `WebSocket` shares the
    // same single-i64-field layout and ships in slice 9e.1
    // (`send_text` / `recv_text` framing protocol).
    "TcpListener",
    "TcpStream",
    // `TcpError` — the `Result[_, TcpError]` error type for `bind` /
    // `accept` / `connect` / `read` / `write`. Scope-0 like its
    // `TlsError` mirror (below) so user code can pattern-match its
    // variants (`Interrupted` / `Other` / `AddrInUse` /
    // `ConnectionRefused` / `PermissionDenied`) without an explicit
    // import. (Added phase-8 line 74 — the named construction-cause
    // variants made naming `TcpError.<variant>` in a `match` the common
    // case; the earlier read/write surface only ever used `Err(_)`, so
    // the missing scope-0 registration went unnoticed.)
    "TcpError",
    "WebSocket",
    // Phase 6 line 236 slice 2 — TLS / HTTPS server-side surface.
    // `TlsListener` mirrors `TcpListener` (struct value carrying the
    // bound listener fd + an opaque `*mut TlsConfig` pointer);
    // `TlsStream` mirrors `TcpStream` (single i64 fd for the
    // post-handshake connection — TLS session state lives in the
    // runtime-side registry). `TlsConfig` is an empty marker type
    // — users never construct one directly; it exists so
    // `*mut TlsConfig` is a nameable type for the `TlsListener.config`
    // field. See `runtime/stdlib/tls.kara`.
    "TlsConfig",
    "TlsListener",
    "TlsStream",
    // Phase-8 line 24 (2026-05-29) — `TlsError` is the
    // `Result[i64, TlsError]` error type for `TlsStream.read /
    // .write / .write_all`. Three variants (`Interrupted`, `Other`,
    // `Protocol`); same shape mirror of `TcpError` plus the
    // rustls-protocol-fault catch-all. Scope-0 like the other
    // structured-error siblings (`IoError`, `HttpError`, `CliError`,
    // …) so user code can pattern-match without an explicit import.
    "TlsError",
    "Base64",
    "Hex",
    "Url",
    "DecodeError",
    // B-2026-08-25-22 — `StableHash` is a namespace struct (never
    // constructed) whose one associated fn is the stable-digest escape hatch.
    // Prelude-scope like `Base64` / `Hex` / `Url`, and for the same reason:
    // the paragraph that sends users here does not also tell them to import
    // anything, and a stability escape hatch behind an import is one more
    // reason to reach for the wrong hash instead.
    "StableHash",
    // Phase 8 `File` handle slice F1 (2026-05-26): stateful file I/O.
    // Constructors `File.open` / `.create` / `.append` return
    // `Result[File, IoError]`; methods `read` / `write` / `flush`
    // operate on a live OS file descriptor. See `phase-8-stdlib-floor.md`
    // "File handle type" entry for the v1 surface + sub-task plan.
    "File",
    // What `File.options()` builds (docs/library/io.md § Files,
    // B-2026-10-15-28).
    "OpenOptions",
    // What `fs.metadata` / `fs.symlink_metadata` return, so a helper can
    // take one (B-2026-10-15-59).
    "Metadata",
    // Phase 8 `BufReader[R]` — buffered reader wrapper (Standard I/O
    // follow-up). `BufReader.new(reader)` / `.with_capacity(reader, cap)`
    // wrap a `File`; `read_line` / `read_to_string` / `read` amortize
    // syscall overhead. See `runtime/stdlib/bufreader.kara`.
    "BufReader",
    // `LinesIter` — line iterator returned by `BufReader.lines()`; drained
    // by a `for` loop yielding `Result[String, IoError]` per line. Non-
    // generic at v1 (concrete element type; wrapped reader erased).
    "LinesIter",
    // `StdinLines` — what `stdin.lines()` returns (io.md § Standard
    // streams), named so a helper can return or take one.
    "StdinLines",
    // Phase 8 `BufWriter[W]` — buffered writer wrapper, the Write-side peer
    // of `BufReader`. `BufWriter.new(writer)` / `.with_capacity(writer, cap)`
    // wrap a `File`; `write` / `flush` amortize syscall overhead, flushing
    // on capacity / explicit `flush()` / drop. See
    // `runtime/stdlib/bufwriter.kara`.
    "BufWriter",
    // Debugger Contract slice 5: `std.runtime` introspection surface.
    // `Runtime` is the empty-marker host for the three `#[compiler_builtin]`
    // dispatch methods; `ParBlockInfo` / `TaskInfo` / `WaitTarget` are the
    // v1 contract data shapes returned by `Runtime.list_par_blocks()` /
    // `Runtime.list_tasks()`. See `runtime/stdlib/runtime.kara`.
    "Runtime",
    "ParBlockInfo",
    "TaskInfo",
    "WaitTarget",
    // Slice F (`std.json`): `Json` enum + `JsonError` struct visible at
    // scope-0 so user code can write `Json.parse(s)`, `match j { Json.Null => ... }`,
    // and pattern-match on the `JsonError` fields without an explicit import.
    "Json",
    "JsonError",
    // `std.cli` (v66 graduation, 2026-05-11): builder-style argument parser.
    // `Parser` / `Arg` / `Args` / `CliError` are the user-facing surface;
    // `ArgEntry` / `FlagEntry` / `ParsedValue` are internal row types that
    // back the parser's per-arg / per-flag / per-value storage and need
    // scope-0 visibility because their literal constructions appear in the
    // baked `runtime/stdlib/cli.kara` source. See `deferred.md § std.cli`.
    // A program reaches them through `import std.cli`
    // (`crate::library_imports`, B-2026-11-08-29).
    "Parser",
    "Arg",
    "Args",
    "CliError",
    "ArgEntry",
    "FlagEntry",
    "ParsedValue",
    // C1 slice (2026-05-16): subcommand + auto --help / --version
    // surface. `Subcommand` is the per-row storage on
    // `Parser.subcommands`; `SubcommandResult` is the v1 flat result
    // the dispatched subcommand fills in (one level of depth — the
    // recursive nesting shape lands when a real user case appears).
    "Subcommand",
    "SubcommandResult",
    // `std.tracing` (v64 backend-platform lift, 2026-05-09): structured
    // logging + span context, OTel-export-ready. `Span` / `LogEvent` /
    // `SpanField` are the user-visible data shapes; `NoOpExporter` is
    // the default (drop-everything) exporter and `StdoutExporter` is the
    // emission surface (renders spans/events to stdout) — both on the
    // `Exporter` trait, which user code can also implement. See
    // `runtime/stdlib/tracing.kara`.
    "Span",
    "LogEvent",
    "SpanField",
    "NoOpExporter",
    "StdoutExporter",
    // `Log` — ambient emission namespace (`Log.info("...")` etc.) over the
    // built-in `StdoutExporter`, no exporter value to thread.
    "Log",
    // `std.process` (v64 backend-platform lift): Command-builder /
    // Child handle / ExitStatus shapes. `EnvVar` is an internal row
    // type that backs `Command.cmd_env` and surfaces at scope-0
    // because its literal construction appears in the baked source.
    // See `runtime/stdlib/process.kara`.
    "Command",
    "Child",
    "ExitStatus",
    "EnvVar",
    // `Stdio` (stdin/stdout/stderr redirection setting for `Command`).
    "Stdio",
    // Captured-pipe handles surfaced by `Child.stdout()` / `.stderr()`
    // / `.stdin()` when the matching stream was spawned `Stdio.Piped`.
    "ChildStdout",
    "ChildStderr",
    "ChildStdin",
    // `Arena[T]` bulk-allocation primitive (v70 arena/handle stdlib
    // graduation). `Arena[T]` / `ArenaRef[T]` / `ArenaCheckpoint` are
    // the user-facing surface. See `runtime/stdlib/arena.kara`.
    "Arena",
    "ArenaRef",
    "ArenaCheckpoint",
    // `Symbol` + `Interner` deduplicating string-handle primitive (v70
    // arena/handle stdlib graduation). `Symbol` is a transparent `i64`
    // handle (`distinct type`); `Interner` is the dedup store. See
    // `runtime/stdlib/interner.kara`.
    "Symbol",
    "Interner",
    // `OnceLock[T]` / `OnceCell[T]` write-once lazy-init cells (phase-8
    // floor). `AlreadySetError[T]` is the `set`-on-filled error type.
    // `OnceLock` is cross-task safe; `OnceCell` is single-task (three
    // structural rules enforce it). See `runtime/stdlib/once.kara`.
    "OnceLock",
    "OnceCell",
    "AlreadySetError",
    // `LazyLock[T]` closure-initialized write-once cell (B-2026-08-26-3).
    // Same `once.kara` module; its initializer is baked in at construction
    // rather than supplied later by `set`, so its surface is `get` alone.
    "LazyLock",
    // `Tensor[T, Shape]` shape-typed N-D container (phase-11 numerical
    // stdlib, interpreter MVP). See `runtime/stdlib/tensor.kara`.
    "Tensor",
    // `Column[T]` nullable 1-D Arrow column (phase-11 data-science
    // stdlib, interpreter MVP). See `runtime/stdlib/column.kara`.
    "Column",
    // `DataFrame` schema-bearing table of named columns (phase-11
    // data-science stdlib, interpreter MVP). See
    // `runtime/stdlib/dataframe.kara`.
    "DataFrame",
    // `LazyFrame` deferred query plan + `LazyExpr` predicate expression
    // (phase-11 LazyDataFrame, interpreter MVP). See
    // `runtime/stdlib/dataframe.kara` / `lazy.kara`.
    "LazyFrame",
    "LazyExpr",
    "LazyGroupBy",
    // `Semaphore` application-layer backpressure primitive (phase-8 P1).
    // See `runtime/stdlib/semaphore.kara`.
    "Semaphore",
    "SemaphoreError",
    // `RateLimiter` token-bucket backpressure primitive (phase-8 P1).
    // See `runtime/stdlib/rate_limiter.kara`.
    "RateLimiter",
    // `BoundedChannel[T]` capacity-bounded backpressure queue (phase-8
    // P1). `OnFull` / `ChannelError` are its companion enums. See
    // `runtime/stdlib/bounded_channel.kara`.
    "BoundedChannel",
    "OnFull",
    "ChannelError",
    // `std.protobuf` (phase-8 P1) — proto3 wire format. `ProtoBuf` is the
    // encoder namespace, `ProtoReader` the decode cursor. See
    // `runtime/stdlib/protobuf.kara`.
    "ProtoBuf",
    "ProtoReader",
    // Phase 6 line 186 slice 1 — `TaskGroup` / `TaskHandle[T]` from
    // `runtime/stdlib/task_group.kara`. `TaskGroup` is the
    // scope-local fan-out container per design.md § Explicit
    // Concurrency lines 9357–9366; `TaskHandle[T]` is the join
    // handle returned by every `spawn` call. The free-fn `spawn`
    // counterpart lives in `PRELUDE_FUNCTIONS` below.
    "TaskGroup",
    // A group that contains its tasks' panics (core-semantics §11.12).
    "IsolatingGroup",
    "TaskHandle",
    // Why a task gave no value: `TaskHandle.try_join`'s error.
    "TaskFailed",
    // `CStr` — the borrowed C-string type produced by `c"..."` literals
    // (design.md § C-String Literals). Scope-0 so the `let s: ref CStr =
    // c"..."` annotation form resolves; the type has no constructible
    // surface (stub struct, no public fields) — values only arise from
    // the literal form at v1. Method surface (`as_ptr` / `len` /
    // `is_empty` / `as_bytes`) dispatches through the typechecker's
    // `infer_cstr_method` arm, not an impl block.
    "CStr",
    // `CString` — the owning, heap-allocated C-string (design.md §
    // C-String Literals, "Owning `CString`"). The `String`↔`CStr` analog:
    // `CString` owns a `{ptr, len, cap}` buffer with a guaranteed trailing
    // NUL (`len` excludes it, `cap == len + 1`), drops normally via the
    // String buffer-free machinery, and `.as_ptr()` hands out the NUL-
    // terminated pointer for FFI. Constructed by `String.to_cstring(ref
    // self) -> Result[CString, NulError]`; no literal form. Method surface
    // (`as_ptr` / `len` / `is_empty` / `as_bytes`) dispatches through the
    // typechecker's `infer_cstring_method` arm, not an impl block.
    "CString",
];

/// Operator and conversion trait names visible without import. Lets
/// `impl Add for Foo` and `where T: Ord` resolve out of the box.
pub const PRELUDE_TRAITS: &[&str] = &[
    "From",
    "Into",
    "TryFrom",
    "TryInto",
    "Add",
    "Sub",
    "Mul",
    "Div",
    "Rem",
    "Neg",
    "Eq",
    // CR-202 slice 5a: `PartialEq` is now a real registered trait
    // (via baked `runtime/stdlib/partial_eq.kara`) rather than a
    // side-set name consulted only through `derived_traits`. Listing
    // it here makes it visible at scope-0 so user code can write
    // `impl PartialEq for ...` and reference the bound in
    // `where T: PartialEq`.
    "PartialEq",
    // CR-202 slice 5c: `PartialOrd` joins as the partial-ordering
    // counterpart to PartialEq.
    "PartialOrd",
    // `std.tracing` exporter trait — see `runtime/stdlib/tracing.kara`.
    "Exporter",
    "Ord",
    // CR-202 slice 5e.
    "Hash",
    // B-2026-08-22-6 — the two companion traits from design.md § `Hash` and
    // `Hasher`. Prelude-visible for the same reason the two selectors are: a
    // user hasher is named inline in a `Map[K, V, H]` annotation, so its
    // `impl BuildHasher for …` / `impl Hasher for …` blocks would otherwise be
    // the only part of the feature needing an import.
    "Hasher",
    "BuildHasher",
    "BitAnd",
    "BitOr",
    "BitXor",
    "Shl",
    "Shr",
    "Not",
    // Phase 7 user-`impl Drop` dispatch — Prereq.1. Bakes the `Drop`
    // trait visible at scope-0 so user code can write
    // `impl Drop for X { fn drop(mut ref self) { ... } }` without
    // an explicit import. Signature validation lives in
    // `typechecker/env_build.rs` (`E_DROP_SIGNATURE_INVALID`).
    "Drop",
    // B-2026-10-06-112 — `Clone` and `Default` are ordinary traits a user
    // type implements by hand as well as by derive (design.md § Copy,
    // Clone and Drop; the standard library's `Default`).
    "Clone",
    "Default",
    "Index",
    "IndexMut",
    "IndexSet",
    "Display",
    // `Error` (design.md §10, B-2026-10-21-22), in
    // `runtime/stdlib/source/error.kara`: scope-0 so a baked module's error
    // type implements it (`impl Error for DecodeError`).
    "Error",
    // CR-202 slice 5g.
    "Debug",
    "Iterator",
    "Iterable",
    "IntoIterator",
    // Slice F (`std.json`): `ToJson` / `FromJson` are user-impl-only in
    // v1 (no derived form); making them prelude-visible lets user types
    // declare `impl ToJson for MyType` without an explicit import.
    "ToJson",
    "FromJson",
    // Phase 6 line 218 slice 2 — `ScopeLocal` sealed marker trait
    // (design.md § ScopeLocal). Used by the typechecker walker
    // `check_scope_local_escape` to identify types that must not
    // escape their creating scope. Currently the only implementer
    // shipped in stdlib is `TaskHandle[T]` (see
    // `runtime/stdlib/task_group.kara`); future scope-bound handles
    // (RAII guards, scope-bound iterators) implement it the same way.
    "ScopeLocal",
    // Reduce/elementwise surface traits (S6a, reduce-elementwise-trait-
    // unification spike): prelude-visible so user code can write
    // `fn f[C: Reduce[i64]](c: ref C)` bounds (and, from S6b on, its
    // own impls) without an import. Declarations in
    // `runtime/stdlib/reduce.kara` / `elementwise_map.kara` /
    // `elementwise_ord.kara`.
    "Reduce",
    "ElementwiseMap",
    "ElementwiseOrd",
    // `Pod`, the bound of `mem.zeroed()` (design.md § Marker traits), in
    // `runtime/stdlib/mem.kara`: written `impl Pod for S { }` as well as
    // derived (B-2026-11-20-117).
    "Pod",
];

/// The variants written bare in an expression: `Option`'s and `Result`'s
/// (design.md § Prelude).
pub const PRELUDE_VARIANTS: &[&str] = &["Some", "None", "Ok", "Err"];

/// Variants of other prelude enums, with their enum. An expression writes
/// them qualified (`Ordering.Less`, strings.md: "its variants are written
/// qualified"); a pattern over a known scrutinee may still write them bare.
/// A bare one in an expression is refused with the qualified form as its fix
/// (B-2026-10-21-32).
pub const PATTERN_VARIANTS: &[(&str, &str)] = &[
    // Ordering — comparison ordering, returned by Ord.cmp
    ("Less", "Ordering"),
    ("Equal", "Ordering"),
    ("Greater", "Ordering"),
    // MemoryOrdering — atomic memory ordering, used by Atomic[T] operations
    ("Relaxed", "MemoryOrdering"),
    ("Acquire", "MemoryOrdering"),
    ("Release", "MemoryOrdering"),
    ("AcqRel", "MemoryOrdering"),
    ("SeqCst", "MemoryOrdering"),
    // Entry[K, V] — Map.entry(k) returns one of these
    ("Occupied", "Entry"),
    ("Vacant", "Entry"),
    // NormalizationForm — Unicode normalization form, taken by String.normalize.
    // Acronyms fold to Type-class per design.md CN-4 (`Nfc`, not `NFC`), which
    // the identifier-class check enforces.
    ("Nfc", "NormalizationForm"),
    ("Nfd", "NormalizationForm"),
    ("Nfkc", "NormalizationForm"),
    ("Nfkd", "NormalizationForm"),
];

/// Ambient program-rooted effect resources — resources whose provider is
/// installed at program start and lives for the program's lifetime. See
/// `docs/design.md § Provider-Rooted Resources` ("Scope of the rule") and
/// § Nondeterminism as an Explicit Resource. User code can reference these
/// without declaring `effect resource Clock;` manually; the interpreter
/// installs a default provider in the base frame so `Clock.now()` etc.
/// resolve deterministically outside any `with_provider` scope.
///
/// The list holds two kinds, and the distinction matters when adding to it:
/// PROVIDER-ROOTED resources with a built-in method surface (`Clock.now()`,
/// `RandomSource`), and CONFLICT-ONLY resources with no methods at all
/// (`Hardware`, `Heap`) that exist so a verb clause naming them resolves and
/// participates in conflict analysis.
///
/// This comment previously read "each name listed here has at least one
/// built-in method implemented by the interpreter", and named `FileSystem`,
/// `Network`, `Heap`, `Stdin` and `Env` as pending. It had gone stale on both
/// counts: four of those five had since landed, and the method-surface
/// criterion excludes the conflict-only kind by construction — which is why
/// `Heap` sat unregistered while design.md used it on 58 lines
/// (B-2026-08-21-29).
pub const PRELUDE_EFFECT_RESOURCES: &[&str] = &[
    "Clock",
    "RandomSource",
    "Env",
    "Stdin",
    "Stdout",
    "Stderr",
    "FileSystem",
    // Slice B follow-up (2026-05-09): `Network` registered alongside
    // the `Server.serve(addr, handler)` declaration in
    // `runtime/stdlib/http.kara`. v1 unifies sends and receives under
    // one resource; surfaced here so user code can write
    // `with sends(Network) receives(Network)` without an explicit
    // `effect resource Network;` declaration.
    "Network",
    // `std.process` (v64 backend-platform lift): every interaction
    // with the OS process table — `Command.spawn` / `Child.wait` /
    // `Child.try_wait` / `Child.kill` — carries `sends(ProcessTable)`.
    // Declared as `effect resource ProcessTable;` in
    // `runtime/stdlib/process.kara`; surfaced here for scope-0
    // visibility so user wrappers can write
    // `with sends(ProcessTable)` without redeclaring it.
    "ProcessTable",
    // The allocator (B-2026-08-21-29). A *conflict-only* resource in exactly
    // the sense `Hardware` below is: no provider methods, nothing to call on
    // it, present so `allocates(Heap)` resolves and participates in conflict
    // analysis.
    //
    // design.md writes `allocates(Heap)` on FIFTY-EIGHT lines and never once
    // declares `effect resource Heap;` — grepped, zero hits in the whole file,
    // code blocks and prose alike — so it treats the name as ambient. It was
    // not, which made every one of those examples uncompilable as printed, for
    // a reason a reader had no way to discover from the document (the
    // requirement itself was established by B-2026-08-02-4).
    //
    // The list comment above used to name `Heap` among the primitives
    // "registered incrementally as their method surfaces land". That criterion
    // never fit: a method surface is what `Clock.now()` has, and `Heap` has no
    // methods by construction — it is the target of a verb, not a provider.
    // `Hardware` is the precedent this follows, not `Clock`.
    "Heap",
    // Memory-mapped I/O (`volatile_read` / `volatile_write` in
    // `runtime/stdlib/intrinsics.kara`). A *conflict-only* resource — it
    // has no provider methods (unlike `Clock`/`RandomSource`), so the
    // `BuiltinDefault` provider installed for it is inert; it exists so
    // device code can declare `reads(Hardware)` / `writes(Hardware)`
    // without an import and MMIO participates in conflict analysis.
    "Hardware",
    // A child process's pipe (`ChildStdout`, `ChildStderr`, `ChildStdin`).
    // Conflict-only, like `Hardware`. An effect on a pipe is rooted at its
    // value (`receives(self)`, `receives(p)`), and the name is for the one
    // place no value can be named: a function type's clause, whose
    // parameters have no names (design.md § Value-rooted resources). No
    // library clause spells it, so a program's own type of the name stays
    // its own.
    "ChildPipe",
];

/// Canonical method order per ambient resource, used by codegen to index
/// a synthesized vtable when a `with_provider[R]` override is pushed onto
/// the runtime provider stack (`src/codegen/provider.rs`). The slot index
/// of a method here is its vtable slot; both the override-vtable emission
/// (at the `with_provider` site) and the call-site runtime dispatch read
/// this table, so they stay in lockstep.
///
/// Covers every ambient method that has a codegen FFI default *and* can be
/// overridden via `with_provider[R]` at runtime. Each entry gets a vtable
/// slot at its position, a minted resource ID (`compile_program` mints one
/// per resource named here), and an override-vs-default runtime branch at
/// the call site (`compile_ambient_dispatch_branch`). The branch phi takes
/// the method's real return type — i64 (`Clock.now`, `RandomSource
/// .next_u64`), the unit-placeholder i64 (`Env.set`, `Stdout/Stderr.*`), a
/// `Vec` struct (`Env.args`), or a `Result` enum (`Env.var`, `Stdin.*`,
/// `FileSystem.*`) — so no slot-method's return shape is special-cased.
///
/// A method absent here has no vtable slot: `ambient_method_index` returns
/// `None`, the call falls straight to its FFI default, and an attempted
/// `with_provider` override of it is a loud codegen error (the
/// no-slot guard in `compile_ambient_resource_method`) rather than a silent
/// fall-through that would diverge from the interpreter. Add a method here
/// when it gains both an FFI lowering and override support.
///
/// Ambient methods are otherwise hardcoded in two places this must stay
/// aligned with: the interpreter's
/// `dispatch_builtin_resource_method_with_values` and codegen's
/// `compile_ambient_resource_method` / `compile_ambient_ffi`.
pub const AMBIENT_RESOURCE_METHODS: &[(&str, &[&str])] = &[
    ("Clock", &["now"]),
    ("Env", &["set", "var", "args"]),
    ("RandomSource", &["next_u64"]),
    ("Stdin", &["read_line", "read_to_string"]),
    ("Stdout", &["print", "println", "flush"]),
    ("Stderr", &["print", "println", "flush"]),
    ("FileSystem", &["read_to_string", "write"]),
];

// ── Baked stdlib source (CR-202 slice 3a) ───────────────────────────
//
// Real Kāra source for prelude types is authored under `runtime/stdlib/*.kara`
// and embedded into the compiler binary via `include_str!`. The pilot scope
// is `Option` only (slice 3); slice 4+ adds one file at a time, retiring the
// corresponding arm of `register_builtin_types` at each step.
//
// 3a is plumbing-only: this constant and [`STDLIB_PROGRAMS`] expose the
// parsed AST for downstream consumption, but no current pipeline code
// reads them. Slice 3c will splice the parsed `EnumDef` for Option into
// the synthetic prelude module's items list, replacing the stub
// `StructDef` that lives in this file today.

/// Primitive-type associated constant value. Stored as a single concrete
/// type per variant so the table can carry both signed and unsigned ranges
/// without lossy widening. The interpreter coerces to `Value::Int(i64)` /
/// `Value::Float(f64)` at consumption; the codegen emits the matching
/// LLVM constant width.
///
/// Const generics slice 2 (2026-05-11) added `Bool`, `Char`, and
/// `EnumVariant` so the const-expression evaluator can carry bool, char,
/// and fieldless-enum literal results. The `Copy` derive is dropped
/// (`EnumVariant`'s `String` payloads break Copy); callers `.clone()`
/// when needed. `I128`/`U128` are not in this slice — they require
/// `IntSize`/`UIntSize` extensions (see phase-5-diagnostics.md § Const
/// generics slice 2b).
#[derive(Debug, Clone, PartialEq)]
pub enum ConstValue {
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    /// 128-bit signed integer (const generics slice 2b, 2026-05-11).
    /// Unlocked by the `IntSize::I128` extension landed alongside.
    /// AST `ExprKind::Integer(i64, _)` literals are bounded to i64
    /// at parse time, so today's source surface produces `I128`
    /// values that fit in i64; larger values land when the lexer /
    /// AST is widened to carry i128 literal bits directly.
    I128(i128),
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    /// 128-bit unsigned integer (const generics slice 2b).
    U128(u128),
    /// 64-bit only in v1 — when 32-bit targets land, swap to a target-
    /// conditional table.
    Usize(u64),
    /// Signed pointer-width. Same v1 caveat as `Usize` above.
    Isize(i64),
    F32(f32),
    F64(f64),
    /// `true` / `false` — produced by the const-expression evaluator
    /// for `ExprKind::Bool` and as the result of every comparison /
    /// logical operator. Permitted as a const-generic param type.
    Bool(bool),
    /// `'a'` — produced by the const-expression evaluator for
    /// `ExprKind::CharLit`. Permitted as a const-generic param type.
    Char(char),
    /// A fieldless-enum variant captured at compile time. `discriminant`
    /// is the variant's declared or auto-assigned tag; the typechecker's
    /// enum registry is the source of truth.
    EnumVariant {
        enum_name: String,
        variant_name: String,
        discriminant: i64,
    },
}

/// Primitive-type associated constants — `i64.MAX` / `f64.INFINITY` /
/// `usize.MAX` etc. The same table feeds the typechecker (returns the
/// correct numeric type for `let x = i64.MAX;`), the interpreter
/// (returns `Value::Int` / `Value::Float` at runtime), and the codegen
/// (emits the matching LLVM constant). Both `i64.MAX` and the
/// theoretical `i64::MAX` syntactic form would dispatch through the
/// same lookup, but only the `.` form parses today (probe 2026-05-10
/// confirmed `::` produces a parser error).
pub static PRIMITIVE_CONSTS: &[(&str, &str, ConstValue)] = &[
    ("i8", "MAX", ConstValue::I8(i8::MAX)),
    ("i8", "MIN", ConstValue::I8(i8::MIN)),
    ("i16", "MAX", ConstValue::I16(i16::MAX)),
    ("i16", "MIN", ConstValue::I16(i16::MIN)),
    ("i32", "MAX", ConstValue::I32(i32::MAX)),
    ("i32", "MIN", ConstValue::I32(i32::MIN)),
    ("i64", "MAX", ConstValue::I64(i64::MAX)),
    ("i64", "MIN", ConstValue::I64(i64::MIN)),
    ("u8", "MAX", ConstValue::U8(u8::MAX)),
    ("u8", "MIN", ConstValue::U8(0)),
    ("u16", "MAX", ConstValue::U16(u16::MAX)),
    ("u16", "MIN", ConstValue::U16(0)),
    ("u32", "MAX", ConstValue::U32(u32::MAX)),
    ("u32", "MIN", ConstValue::U32(0)),
    ("u64", "MAX", ConstValue::U64(u64::MAX)),
    ("u64", "MIN", ConstValue::U64(0)),
    // The 128-bit widths' limits (B-2026-11-07-17).
    ("i128", "MAX", ConstValue::I128(i128::MAX)),
    ("i128", "MIN", ConstValue::I128(i128::MIN)),
    ("u128", "MAX", ConstValue::U128(u128::MAX)),
    ("u128", "MIN", ConstValue::U128(0)),
    ("usize", "MAX", ConstValue::Usize(u64::MAX)),
    ("usize", "MIN", ConstValue::Usize(0)),
    ("isize", "MAX", ConstValue::Isize(i64::MAX)),
    ("isize", "MIN", ConstValue::Isize(i64::MIN)),
    // The integer types' bit widths, an `i64` as every count is in Kāra
    // (B-2026-11-18-9).
    ("i8", "BITS", ConstValue::I64(8)),
    ("i16", "BITS", ConstValue::I64(16)),
    ("i32", "BITS", ConstValue::I64(32)),
    ("i64", "BITS", ConstValue::I64(64)),
    ("i128", "BITS", ConstValue::I64(128)),
    ("isize", "BITS", ConstValue::I64(64)),
    ("u8", "BITS", ConstValue::I64(8)),
    ("u16", "BITS", ConstValue::I64(16)),
    ("u32", "BITS", ConstValue::I64(32)),
    ("u64", "BITS", ConstValue::I64(64)),
    ("u128", "BITS", ConstValue::I64(128)),
    ("usize", "BITS", ConstValue::I64(64)),
    ("f32", "INFINITY", ConstValue::F32(f32::INFINITY)),
    ("f32", "NEG_INFINITY", ConstValue::F32(f32::NEG_INFINITY)),
    ("f32", "MAX", ConstValue::F32(f32::MAX)),
    ("f32", "MIN", ConstValue::F32(f32::MIN)),
    ("f32", "MIN_POSITIVE", ConstValue::F32(f32::MIN_POSITIVE)),
    ("f32", "NAN", ConstValue::F32(f32::NAN)),
    ("f32", "EPSILON", ConstValue::F32(f32::EPSILON)),
    ("f32", "PI", ConstValue::F32(std::f32::consts::PI)),
    ("f32", "TAU", ConstValue::F32(std::f32::consts::TAU)),
    ("f32", "E", ConstValue::F32(std::f32::consts::E)),
    ("f64", "INFINITY", ConstValue::F64(f64::INFINITY)),
    ("f64", "NEG_INFINITY", ConstValue::F64(f64::NEG_INFINITY)),
    ("f64", "MAX", ConstValue::F64(f64::MAX)),
    ("f64", "MIN", ConstValue::F64(f64::MIN)),
    ("f64", "MIN_POSITIVE", ConstValue::F64(f64::MIN_POSITIVE)),
    ("f64", "NAN", ConstValue::F64(f64::NAN)),
    ("f64", "EPSILON", ConstValue::F64(f64::EPSILON)),
    ("f64", "PI", ConstValue::F64(std::f64::consts::PI)),
    ("f64", "TAU", ConstValue::F64(std::f64::consts::TAU)),
    ("f64", "E", ConstValue::F64(std::f64::consts::E)),
];

/// Look up a primitive-type associated constant by `(type_name, const_name)`.
/// Returns `None` when no entry exists — callers fall through to whatever
/// default the surrounding dispatch site uses (typechecker silent
/// `Type::Error`; interpreter / codegen panic with a "should be caught by
/// resolver / typechecker" message under the existing field-access
/// fallback).
pub fn lookup_primitive_const(type_name: &str, const_name: &str) -> Option<&'static ConstValue> {
    // `isize` and `usize` are 32-bit on wasm32 (design.md §5,
    // B-2026-11-16-324).
    static WASM32: [(&str, &str, ConstValue); 6] = [
        ("usize", "MAX", ConstValue::Usize(u32::MAX as u64)),
        ("usize", "MIN", ConstValue::Usize(0)),
        ("usize", "BITS", ConstValue::I64(32)),
        ("isize", "MAX", ConstValue::Isize(i32::MAX as i64)),
        ("isize", "MIN", ConstValue::Isize(i32::MIN as i64)),
        ("isize", "BITS", ConstValue::I64(32)),
    ];
    if crate::target::active_target_is_wasm() {
        if let Some((_, _, v)) = WASM32
            .iter()
            .find(|(t, c, _)| *t == type_name && *c == const_name)
        {
            return Some(v);
        }
    }
    PRIMITIVE_CONSTS
        .iter()
        .find(|(t, c, _)| *t == type_name && *c == const_name)
        .map(|(_, _, v)| v)
}

/// `ExitCode.SUCCESS` / `ExitCode.FAILURE` paren-free associated
/// constants (Phase-8 entry-point contract Slice B). Returns the raw
/// `i32` exit code — `0` for `SUCCESS`, `1` for `FAILURE` — or `None`
/// for any other field. Deliberately separate from `PRIMITIVE_CONSTS`:
/// these resolve to the `ExitCode` *distinct type*, not a bare `i32`,
/// so they cannot flow through `primitive_const_type` (which would
/// mistype `main() -> ExitCode { ExitCode.SUCCESS }`). The field-access
/// intercepts in the typechecker / interpreter / codegen each consult
/// this and then wrap the result in the type / value / LLVM constant
/// appropriate to that phase. The literal `1` (not the platform
/// `EXIT_FAILURE`) matches the `Err`-exit code in design.md § Entry
/// Point for byte-reproducible behavior across platforms.
pub fn lookup_exitcode_const(type_name: &str, const_name: &str) -> Option<i32> {
    if type_name != "ExitCode" {
        return None;
    }
    match const_name {
        "SUCCESS" => Some(0),
        "FAILURE" => Some(1),
        _ => None,
    }
}

/// The library types whose methods have Kāra bodies in [`LIBRARY_SOURCES`]
/// (redesign A2).
pub const LIBRARY_SOURCE_TYPES: &[&str] = &[
    "Option",
    "Result",
    "Vec",
    "Range",
    "RangeInclusive",
    "RangeFrom",
    "RangeTo",
    "RangeToInclusive",
    "RangeFull",
    "Set",
    "SortedSet",
    "Map",
    "SortedMap",
    "String",
    "StringSlice",
    "Slice",
    "VecDeque",
    "Receiver",
    // `send_timeout` (runtime/stdlib/source/channel_timeout.kara).
    "Sender",
    // `write_all` (runtime/stdlib/source/file_write_all.kara).
    "File",
];

/// Library methods written in Kāra (redesign A2), from
/// `runtime/stdlib/source/`. The MIR pipeline appends them to the program and
/// type-checks calls of a [`LIBRARY_SOURCE_TYPES`] method through them
/// ([`crate::typechecker::TypeChecker::library_methods_from_source`]). The
/// legacy pipeline never reads them; its hard-coded arms stay until it is
/// deleted.
pub const LIBRARY_SOURCES: &[(&str, &str)] = &[
    (
        "source/option.kara",
        include_str!("../runtime/stdlib/source/option.kara"),
    ),
    (
        "source/result.kara",
        include_str!("../runtime/stdlib/source/result.kara"),
    ),
    (
        "source/iter.kara",
        include_str!("../runtime/stdlib/source/iter.kara"),
    ),
    (
        "source/collections.kara",
        include_str!("../runtime/stdlib/source/collections.kara"),
    ),
    // `i64.bits` / `i64.submasks` (B-2026-12-25-12).
    (
        "source/bits.kara",
        include_str!("../runtime/stdlib/source/bits.kara"),
    ),
    (
        "source/range.kara",
        include_str!("../runtime/stdlib/source/range.kara"),
    ),
    (
        "source/alloc_error.kara",
        include_str!("../runtime/stdlib/source/alloc_error.kara"),
    ),
    (
        "source/io_error.kara",
        include_str!("../runtime/stdlib/source/io_error.kara"),
    ),
    // The other baked error types' `Display` (design.md §10).
    (
        "source/library_errors.kara",
        include_str!("../runtime/stdlib/source/library_errors.kara"),
    ),
    (
        "source/ordering.kara",
        include_str!("../runtime/stdlib/source/ordering.kara"),
    ),
    (
        "source/parse.kara",
        include_str!("../runtime/stdlib/source/parse.kara"),
    ),
    // `Error` and `AnyError` (design.md §10; B-2026-10-21-22).
    (
        "source/error.kara",
        include_str!("../runtime/stdlib/source/error.kara"),
    ),
    // Already all Kāra (a `Vec`-backed heap), so a copy of the baked file is
    // appended: the checker then skips the baked copy of the struct and its
    // `impl`, and the program's copy is the one MIR lowers. The copy's
    // `peek` is a view, as the spec gives it.
    (
        "source/priority_queue.kara",
        include_str!("../runtime/stdlib/source/priority_queue.kara"),
    ),
    (
        "source/sync.kara",
        include_str!("../runtime/stdlib/source/sync.kara"),
    ),
    (
        "source/panic.kara",
        include_str!("../runtime/stdlib/source/panic.kara"),
    ),
    (
        "source/comptime.kara",
        include_str!("../runtime/stdlib/source/comptime.kara"),
    ),
    (
        "source/table_hash.kara",
        include_str!("../runtime/stdlib/source/table_hash.kara"),
    ),
    (
        "source/dyn_shims.kara",
        include_str!("../runtime/stdlib/source/dyn_shims.kara"),
    ),
    // A built-in type's method named as a value (B-2026-11-24-7).
    (
        "source/method_values.kara",
        include_str!("../runtime/stdlib/source/method_values.kara"),
    ),
];

/// Embedded stdlib sources, keyed by their on-disk basename (relative to
/// `runtime/stdlib/`). Sources are baked at compile time via `include_str!`
/// so the resulting binary is self-contained.
pub const STDLIB_SOURCES: &[(&str, &str)] = &[
    ("option.kara", include_str!("../runtime/stdlib/option.kara")),
    ("result.kara", include_str!("../runtime/stdlib/result.kara")),
    ("vec.kara", include_str!("../runtime/stdlib/vec.kara")),
    (
        "vec_deque.kara",
        include_str!("../runtime/stdlib/vec_deque.kara"),
    ),
    ("map.kara", include_str!("../runtime/stdlib/map.kara")),
    (
        "sorted_set.kara",
        include_str!("../runtime/stdlib/sorted_set.kara"),
    ),
    (
        "sorted_map.kara",
        include_str!("../runtime/stdlib/sorted_map.kara"),
    ),
    (
        "priority_queue.kara",
        include_str!("../runtime/stdlib/priority_queue.kara"),
    ),
    (
        "channel.kara",
        include_str!("../runtime/stdlib/channel.kara"),
    ),
    ("sender.kara", include_str!("../runtime/stdlib/sender.kara")),
    (
        "receiver.kara",
        include_str!("../runtime/stdlib/receiver.kara"),
    ),
    ("set.kara", include_str!("../runtime/stdlib/set.kara")),
    (
        "peekable.kara",
        include_str!("../runtime/stdlib/peekable.kara"),
    ),
    ("atomic.kara", include_str!("../runtime/stdlib/atomic.kara")),
    ("mutex.kara", include_str!("../runtime/stdlib/mutex.kara")),
    (
        "volatile_cell.kara",
        include_str!("../runtime/stdlib/volatile_cell.kara"),
    ),
    (
        "critical_section.kara",
        include_str!("../runtime/stdlib/critical_section.kara"),
    ),
    ("f32.kara", include_str!("../runtime/stdlib/f32.kara")),
    ("f64.kara", include_str!("../runtime/stdlib/f64.kara")),
    ("f16.kara", include_str!("../runtime/stdlib/f16.kara")),
    ("bf16.kara", include_str!("../runtime/stdlib/bf16.kara")),
    ("stats.kara", include_str!("../runtime/stdlib/stats.kara")),
    ("regex.kara", include_str!("../runtime/stdlib/regex.kara")),
    // B-2026-08-25-22 — `StableHash.siphash24`, the versioned stable digest
    // design.md § `Hash` and `Hasher`'s stability policy sends users to when
    // `Hash` (per-process seeded, deliberately unstable) is the wrong tool.
    (
        "stable_hash.kara",
        include_str!("../runtime/stdlib/stable_hash.kara"),
    ),
    ("http.kara", include_str!("../runtime/stdlib/http.kara")),
    // Phase 6 line 17 — `TcpListener` stdlib type composing through
    // the `karac_park_on_fd` leaf parking primitive (Slice 6 + 7).
    ("tcp.kara", include_str!("../runtime/stdlib/tcp.kara")),
    // Phase 6 line 17 slice 9e.1 — `WebSocket` stdlib type with
    // RFC 6455 text-frame send/recv. Depends on `tcp.kara` for the
    // `TcpError` enum reused as the structured-error type.
    ("ws.kara", include_str!("../runtime/stdlib/ws.kara")),
    // Phase 6 line 236 slice 2 — `TlsListener` / `TlsStream` /
    // `TlsConfig` stdlib surface for server-side TLS. Composes
    // through `runtime/src/tls.rs` (slice 1's rustls FFI). Reuses
    // `TcpError` from `tcp.kara` for read / write error variants.
    ("tls.kara", include_str!("../runtime/stdlib/tls.kara")),
    // Phase 6 line 186 slice 1 — `TaskGroup` / `TaskHandle[T]` /
    // free-fn `spawn`. Typechecker-only landing at v1 (codegen
    // ships with slice 4 of the same tracker entry).
    (
        "task_group.kara",
        include_str!("../runtime/stdlib/task_group.kara"),
    ),
    (
        "encoding.kara",
        include_str!("../runtime/stdlib/encoding.kara"),
    ),
    (
        "ordering.kara",
        include_str!("../runtime/stdlib/ordering.kara"),
    ),
    (
        "memory_ordering.kara",
        include_str!("../runtime/stdlib/memory_ordering.kara"),
    ),
    (
        "normalization_form.kara",
        include_str!("../runtime/stdlib/normalization_form.kara"),
    ),
    ("entry.kara", include_str!("../runtime/stdlib/entry.kara")),
    (
        "discriminant_error.kara",
        include_str!("../runtime/stdlib/discriminant_error.kara"),
    ),
    (
        "io_error.kara",
        include_str!("../runtime/stdlib/io_error.kara"),
    ),
    (
        "var_error.kara",
        include_str!("../runtime/stdlib/var_error.kara"),
    ),
    (
        "alloc_error.kara",
        include_str!("../runtime/stdlib/alloc_error.kara"),
    ),
    (
        "utf8_error.kara",
        include_str!("../runtime/stdlib/utf8_error.kara"),
    ),
    (
        "nul_error.kara",
        include_str!("../runtime/stdlib/nul_error.kara"),
    ),
    // Phase-8 entry-point contract Slice B: `ExitCode` newtype, one of
    // the three legal `main()` return types. `distinct type = i32`;
    // `SUCCESS` / `FAILURE` are intercepted associated constants (see
    // `lookup_exitcode_const`). No deps — order-independent.
    (
        "exitcode.kara",
        include_str!("../runtime/stdlib/exitcode.kara"),
    ),
    ("index.kara", include_str!("../runtime/stdlib/index.kara")),
    ("from.kara", include_str!("../runtime/stdlib/from.kara")),
    ("into.kara", include_str!("../runtime/stdlib/into.kara")),
    (
        "try_from.kara",
        include_str!("../runtime/stdlib/try_from.kara"),
    ),
    (
        "try_into.kara",
        include_str!("../runtime/stdlib/try_into.kara"),
    ),
    (
        "iterator.kara",
        include_str!("../runtime/stdlib/iterator.kara"),
    ),
    (
        "into_iterator.kara",
        include_str!("../runtime/stdlib/into_iterator.kara"),
    ),
    (
        "iterable.kara",
        include_str!("../runtime/stdlib/iterable.kara"),
    ),
    ("not.kara", include_str!("../runtime/stdlib/not.kara")),
    // Phase 7 user-`impl Drop` dispatch — Prereq.1. Bakes the `Drop`
    // trait so user code can write `impl Drop for X { fn drop(mut ref
    // self) { ... } }` without an inline trait declaration. See
    // `runtime/stdlib/drop.kara` for the rationale + signature rule.
    ("drop.kara", include_str!("../runtime/stdlib/drop.kara")),
    (
        "partial_eq.kara",
        include_str!("../runtime/stdlib/partial_eq.kara"),
    ),
    ("eq.kara", include_str!("../runtime/stdlib/eq.kara")),
    (
        "partial_ord.kara",
        include_str!("../runtime/stdlib/partial_ord.kara"),
    ),
    ("ord.kara", include_str!("../runtime/stdlib/ord.kara")),
    ("hash.kara", include_str!("../runtime/stdlib/hash.kara")),
    (
        "display.kara",
        include_str!("../runtime/stdlib/display.kara"),
    ),
    ("debug.kara", include_str!("../runtime/stdlib/debug.kara")),
    ("add.kara", include_str!("../runtime/stdlib/add.kara")),
    ("sub.kara", include_str!("../runtime/stdlib/sub.kara")),
    ("mul.kara", include_str!("../runtime/stdlib/mul.kara")),
    ("div.kara", include_str!("../runtime/stdlib/div.kara")),
    ("rem.kara", include_str!("../runtime/stdlib/rem.kara")),
    ("neg.kara", include_str!("../runtime/stdlib/neg.kara")),
    ("bitand.kara", include_str!("../runtime/stdlib/bitand.kara")),
    ("bitor.kara", include_str!("../runtime/stdlib/bitor.kara")),
    ("bitxor.kara", include_str!("../runtime/stdlib/bitxor.kara")),
    ("shl.kara", include_str!("../runtime/stdlib/shl.kara")),
    ("shr.kara", include_str!("../runtime/stdlib/shr.kara")),
    ("io.kara", include_str!("../runtime/stdlib/io.kara")),
    (
        "runtime.kara",
        include_str!("../runtime/stdlib/runtime.kara"),
    ),
    // Slice F (`std.json`).
    ("json.kara", include_str!("../runtime/stdlib/json.kara")),
    // `std.cli` builder-style argument parser (v66 graduation).
    ("cli.kara", include_str!("../runtime/stdlib/cli.kara")),
    // `std.tracing` structured logging + spans (v64 backend-platform lift).
    (
        "tracing.kara",
        include_str!("../runtime/stdlib/tracing.kara"),
    ),
    // `std.process` Command / Child / ExitStatus + ProcessTable resource
    // (v64 backend-platform lift). Surface only — OS-touching methods
    // return placeholder Err pending a follow-up intrinsic slice.
    (
        "process.kara",
        include_str!("../runtime/stdlib/process.kara"),
    ),
    // `Arena[T]` bulk-allocation primitive (v70 arena/handle stdlib
    // graduation). Surface + single-lifetime interpreter intrinsic
    // (`push` / `get` / `high_water_mark` / `rewind_to` / `len`);
    // codegen lowering deferred (interpreter-only, like `Pool[T]`).
    ("arena.kara", include_str!("../runtime/stdlib/arena.kara")),
    // `Symbol` + `Interner` deduplicating string-handle primitive (v70
    // arena/handle stdlib graduation). Surface + interpreter intrinsic
    // (`intern` / `resolve` / `len`); codegen lowering deferred
    // (interpreter-only, like `Pool[T]` / `Arena[T]`).
    (
        "interner.kara",
        include_str!("../runtime/stdlib/interner.kara"),
    ),
    // `OnceLock[T]` / `OnceCell[T]` write-once lazy-init cells (phase-8
    // floor). Surface + interpreter intrinsic (`set` / `get` /
    // `get_or_init` / `is_set`); codegen lowering deferred
    // (interpreter-only, like `Pool[T]` / `Arena[T]`).
    ("once.kara", include_str!("../runtime/stdlib/once.kara")),
    // `Semaphore` application-layer backpressure primitive (phase-8 P1).
    // Surface + collapsed single-threaded intrinsic (immediate-serve-or-
    // timeout); the parking-with-timeout backend lands with the event loop.
    (
        "semaphore.kara",
        include_str!("../runtime/stdlib/semaphore.kara"),
    ),
    // `RateLimiter` token-bucket backpressure primitive (phase-8 P1).
    // Synchronous `try_acquire`; the async waiting `acquire` lands with
    // the event loop.
    (
        "rate_limiter.kara",
        include_str!("../runtime/stdlib/rate_limiter.kara"),
    ),
    // `BoundedChannel[T]` capacity-bounded backpressure queue (phase-8
    // P1). FailFast send + non-blocking recv in v1; Block's park lands
    // with the event loop.
    (
        "bounded_channel.kara",
        include_str!("../runtime/stdlib/bounded_channel.kara"),
    ),
    // `std.protobuf` proto3 wire format (phase-8 P1) — slice 1: the pure-Kāra
    // wire codec (`ProtoBuf` encoders + `ProtoReader` cursor). Schema-driven
    // codegen (`#[derive(Message)]`, `.proto` comptime parsing) layers on top.
    (
        "protobuf.kara",
        include_str!("../runtime/stdlib/protobuf.kara"),
    ),
    // `BufReader[R]` buffered reader wrapper (phase-8 Standard I/O
    // follow-up). Wraps a `File` reader (concretely, at v1) with an
    // internal buffer so per-call syscall overhead amortizes. Surface +
    // collapsed interpreter intrinsic; see `runtime/stdlib/bufreader.kara`.
    (
        "bufreader.kara",
        include_str!("../runtime/stdlib/bufreader.kara"),
    ),
    // `BufWriter[W]` buffered writer wrapper (phase-8 Standard I/O
    // follow-up). The Write-side peer of `BufReader`: wraps a `File`
    // writer (concretely, at v1) with an internal buffer so per-call
    // syscall overhead amortizes. Surface + collapsed interpreter
    // intrinsic; see `runtime/stdlib/bufwriter.kara`.
    (
        "bufwriter.kara",
        include_str!("../runtime/stdlib/bufwriter.kara"),
    ),
    // Compile-time layout introspection — `size_of[T]()` / `align_of[T]()`
    // (the `offset_of[T](field)` arm is a parser special-form, not a
    // stdlib function — see `runtime/stdlib/intrinsics.kara`).
    (
        "intrinsics.kara",
        include_str!("../runtime/stdlib/intrinsics.kara"),
    ),
    // `std.mem` — `swap` / `replace` move-without-drop primitives (roadmap
    // Phase 8 § std.mem). `#[compiler_builtin]` intrinsics intercepted at
    // the call site in the interpreter and codegen (they operate through
    // `mut ref` places, which safe source can't move out of).
    ("mem.kara", include_str!("../runtime/stdlib/mem.kara")),
    // The reduce/elementwise surface traits (S6a of the
    // reduce-elementwise-trait-unification spike). Registered BEFORE
    // tensor.kara / column.kara, whose impl blocks reference them.
    // `Reduce[T]` is implemented by Column/Tensor; the two Elementwise
    // traits are declaration-only until S6c.
    ("reduce.kara", include_str!("../runtime/stdlib/reduce.kara")),
    (
        "elementwise_map.kara",
        include_str!("../runtime/stdlib/elementwise_map.kara"),
    ),
    (
        "elementwise_ord.kara",
        include_str!("../runtime/stdlib/elementwise_ord.kara"),
    ),
    // `Tensor[T, Shape]` shape-typed N-D container (phase-11 numerical
    // stdlib). Interpreter MVP: zeros/ones/full + shape/rank + tuple
    // indexing; see `runtime/stdlib/tensor.kara`.
    ("tensor.kara", include_str!("../runtime/stdlib/tensor.kara")),
    // `Column[T]` nullable 1-D Arrow column — constructors, push/push_null,
    // null accessors, `c[i] -> Option[T]` indexing; see
    // `runtime/stdlib/column.kara`.
    ("column.kara", include_str!("../runtime/stdlib/column.kara")),
    // `DataFrame` schema-bearing table of named columns — new/insert,
    // column lookup, has_column/column_names/width/height; see
    // `runtime/stdlib/dataframe.kara`.
    (
        "dataframe.kara",
        include_str!("../runtime/stdlib/dataframe.kara"),
    ),
    // `std.time` — native async `sleep_ms` (the leaf `suspends` timer
    // primitive; auto-par divergence slice A2a-2.2). See
    // `runtime/stdlib/time.kara`.
    ("time.kara", include_str!("../runtime/stdlib/time.kara")),
];

/// Phase-10 (`std.web`): baked stdlib modules that are GATED — real Kāra
/// source compiled into the binary like [`STDLIB_SOURCES`], but **not**
/// part of the prelude. Nothing here reaches the resolver's scope-0, the
/// `PRELUDE_*` name lists, or the typechecker's `register_baked_stdlib`
/// walk; the only path into user scope is an explicit
/// `import std.web.{Display, ...};` resolved against the synthetic
/// modules [`build_program_tree`] splices in from
/// [`synthetic_gated_modules`]. This is the design.md § "Web / Host
/// Effect Vocabulary" module-gating rule: native-only compilations must
/// never see these resource names, so server-only programs' effect
/// inference stays free of web-host noise.
///
/// Each entry is `(module path segments, source)` — unlike
/// `STDLIB_SOURCES`, the module path is explicit because these files
/// define real (non-prelude) module identities.
///
/// [`build_program_tree`]: crate::module::build_program_tree
pub const GATED_STDLIB_SOURCES: &[(&[&str], &str)] = &[
    (&["std", "web"], include_str!("../runtime/stdlib/web.kara")),
    (
        &["std", "web", "net"],
        include_str!("../runtime/stdlib/web_net.kara"),
    ),
    (
        &["std", "web", "time"],
        include_str!("../runtime/stdlib/web_time.kara"),
    ),
    (
        &["std", "web", "events"],
        include_str!("../runtime/stdlib/web_events.kara"),
    ),
    (
        &["std", "wasi"],
        include_str!("../runtime/stdlib/wasi.kara"),
    ),
    (
        &["std", "secret"],
        include_str!("../runtime/stdlib/secret.kara"),
    ),
    (
        &["std", "embeddings"],
        include_str!("../runtime/stdlib/embeddings.kara"),
    ),
    (
        &["std", "lazy"],
        include_str!("../runtime/stdlib/lazy.kara"),
    ),
    (
        &["std", "autograd"],
        include_str!("../runtime/stdlib/autograd.kara"),
    ),
    (
        &["std", "path"],
        include_str!("../runtime/stdlib/path.kara"),
    ),
    (
        &["std", "encoding"],
        include_str!("../runtime/stdlib/std_encoding.kara"),
    ),
    // `std.crypto`'s interoperability digests over `ring` natives
    // (docs/library/crypto.md); the rest of `std.crypto` is deferred.
    (
        &["std", "crypto"],
        include_str!("../runtime/stdlib/std_crypto.kara"),
    ),
    (
        &["std", "crypto", "sha2"],
        include_str!("../runtime/stdlib/std_crypto_sha2.kara"),
    ),
    (
        &["std", "crypto", "hmac"],
        include_str!("../runtime/stdlib/std_crypto_hmac.kara"),
    ),
    (
        &["std", "crypto", "legacy"],
        include_str!("../runtime/stdlib/std_crypto_legacy.kara"),
    ),
    // `std.time` is also a module of globals (`Clock`, `sleep_ms`); its
    // Kāra items are spliced beside them.
    (
        &["std", "time"],
        include_str!("../runtime/stdlib/std_time.kara"),
    ),
    // `std.pool`: connection pools (docs/library/pool.md). It imports
    // `std.time`'s `Duration`, which no prelude file can name.
    (
        &["std", "pool"],
        include_str!("../runtime/stdlib/std_pool.kara"),
    ),
    (
        &["std", "random"],
        include_str!("../runtime/stdlib/std_random.kara"),
    ),
    (
        &["std", "uuid"],
        include_str!("../runtime/stdlib/std_uuid.kara"),
    ),
    // `std.process` is also a module of globals (`Command`, `Child`, ...).
    (
        &["std", "process"],
        include_str!("../runtime/stdlib/std_process.kara"),
    ),
    // `std.cmp`: `Reverse` (library/core-types.md § Reverse; B-2026-11-10-41).
    // `Ordering`, `min` and `max` are the prelude's.
    (
        &["std", "cmp"],
        include_str!("../runtime/stdlib/std_cmp.kara"),
    ),
    // `std.log` (docs/library/log.md; B-2026-10-27-20).
    (
        &["std", "log"],
        include_str!("../runtime/stdlib/std_log.kara"),
    ),
    // `std.runtime` (design.md § Debugger contract; B-2026-11-05-18) is
    // also a module of globals (`Runtime`, `TaskInfo`, ...).
    (
        &["std", "runtime"],
        include_str!("../runtime/stdlib/std_runtime.kara"),
    ),
];

/// Whether a library source (the prelude's or a gated module's) declares
/// `effect resource {name}`. Those resources are the library's to give a
/// provider trait; until it does, binding one is not the user's error
/// (core-semantics.md §14.1, B-2026-10-20-8).
pub fn library_declares_resource(name: &str) -> bool {
    static NAMES: LazyLock<std::collections::HashSet<String>> = LazyLock::new(|| {
        let mut names = std::collections::HashSet::new();
        let sources = STDLIB_SOURCES
            .iter()
            .map(|(_, s)| *s)
            .chain(GATED_STDLIB_SOURCES.iter().map(|(_, s)| *s));
        for src in sources {
            for line in src.lines() {
                if let Some(rest) = line.trim_start().strip_prefix("effect resource ") {
                    let n: String = rest
                        .chars()
                        .take_while(|c| c.is_alphanumeric() || *c == '_')
                        .collect();
                    if !n.is_empty() {
                        names.insert(n);
                    }
                }
            }
        }
        names
    });
    NAMES.contains(name)
}

/// Parsed AST of every entry in [`STDLIB_SOURCES`]. Parsed lazily on first
/// access and cached for the lifetime of the process. The vector preserves
/// the source order from `STDLIB_SOURCES`, so callers that need
/// deterministic load order (e.g. resolve trait/struct dependencies) get
/// it for free.
///
/// Panics if any baked source fails to parse — a parse failure indicates
/// a bug in the stdlib source itself, not in user code, and there is no
/// recoverable path. The error message names the offending file so the
/// fix is obvious.
///
/// Each source is parsed at its own [`stdlib_span_base`], past any program
/// text: a trait default body checked for an impl (`Hasher.write_u8` for the
/// library's `TableKeyBytes`) records its expression types under its own
/// spans, which at offset 0 landed on the user's expressions at the same
/// offsets (B-2026-10-28-7).
pub static STDLIB_PROGRAMS: LazyLock<Vec<(&'static str, Program)>> = LazyLock::new(|| {
    let mut out = Vec::with_capacity(STDLIB_SOURCES.len());
    for (i, &(name, src)) in STDLIB_SOURCES.iter().enumerate() {
        let parsed = crate::parse_at_offset(src, stdlib_span_base(i));
        if !parsed.errors.is_empty() {
            let msgs = parsed
                .errors
                .iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join("\n  ");
            panic!(
                "baked stdlib source `{}` failed to parse:\n  {}",
                name, msgs
            );
        }
        out.push((name, parsed.program));
    }
    out
});

/// Per-stdlib-type variance declarations (design.md § Variance), keyed
/// by type name → per-parameter variance vector in declaration order.
/// Derived from the explicit `+T` / `-T` / `=T` markers on baked stdlib
/// struct/enum declarations ([`STDLIB_PROGRAMS`] + [`GATED_STDLIB_PROGRAMS`]),
/// plus hardcoded entries for parametric pseudo-types with no syntactic
/// declaration surface (`Iterator`, `Array` — see
/// `register_compiler_intrinsic_env`).
///
/// Consulted by the typechecker's `types_compatible` Named-type arm to
/// gate generic-argument subtyping per slot: `+T` slots accept
/// refinement-to-base widening, `=T` slots demand mutual compatibility,
/// `-T` slots flip the direction. Types absent from this table — every
/// user-defined type — are invariant in all parameters (user-side
/// variance declarations are rejected with `E_VARIANCE_USER_DECL_NOT_YET`
/// at v1).
///
/// Known narrowing: the lookup is name-keyed, so a user type that
/// *shadows* a covariant stdlib name (`struct Option[T] {...}` — the
/// resolver allows prelude shadowing) inherits the stdlib entry's
/// variance at compatibility-check time. Shadowing a prelude type AND
/// relying on generic-arg invariance with refinement arguments is a
/// corner the name-keyed table accepts at v1; the fix (def-site-keyed
/// lookup) requires threading decl identity into `Type::Named`.
pub static STDLIB_VARIANCE: LazyLock<HashMap<String, Vec<Variance>>> = LazyLock::new(|| {
    let mut table: HashMap<String, Vec<Variance>> = HashMap::new();
    // `Iterator` is a trait + a compiler-intrinsic parametric
    // pseudo-struct (runtime/stdlib/iterator.kara documents the split);
    // there is no syntactic generic-param list to mark. Audit:
    // `Iterator[+T]` — produces `T`s, never consumes one.
    table.insert("Iterator".to_string(), vec![Variance::Covariant]);
    // `Array[=T, const N]` — compiler-intrinsic; invariant in T
    // (mutable through `mut ref`).
    table.insert("Array".to_string(), vec![Variance::Invariant]);
    let programs = STDLIB_PROGRAMS
        .iter()
        .map(|(_, p)| p)
        .chain(GATED_STDLIB_PROGRAMS.iter().map(|(_, p)| *p));
    for program in programs {
        for item in &program.items {
            let (name, generics) = match item {
                Item::StructDef(s) => (&s.name, &s.generic_params),
                Item::EnumDef(e) => (&e.name, &e.generic_params),
                _ => continue,
            };
            let Some(gp) = generics else { continue };
            let variances: Vec<Variance> = gp
                .params
                .iter()
                .filter(|p| !p.is_const && !p.is_variadic_shape)
                .map(|p| p.variance)
                .collect();
            if !variances.is_empty() {
                table.insert(name.clone(), variances);
            }
        }
    }
    table
});

/// Per-slot variance lookup for a named type. `None` for types with no
/// stdlib variance declaration — callers treat every slot as invariant.
pub fn stdlib_variance(name: &str) -> Option<&'static [Variance]> {
    STDLIB_VARIANCE.get(name).map(|v| v.as_slice())
}

/// Parsed AST of every entry in [`GATED_STDLIB_SOURCES`]. Same contract as
/// [`STDLIB_PROGRAMS`] (lazy, cached, panics on parse failure — a broken
/// baked source is a compiler bug, not user error), keyed by module path
/// instead of file name.
///
/// Each module's spans start at [`gated_span_base`] of its index, past any
/// program text, so its items keep offsets of their own once spliced into a
/// program and a diagnostic in one is known to be the module's
/// (B-2026-10-15-107): parsed from 0, they shared the program's offsets.
pub static GATED_STDLIB_PROGRAMS: LazyLock<Vec<(Vec<String>, &'static Program)>> =
    LazyLock::new(|| {
        GATED_STDLIB_SOURCES
            .iter()
            .enumerate()
            .map(|(i, &(path, _))| {
                let path: Vec<String> = path.iter().map(|s| s.to_string()).collect();
                (path, gated_stdlib_program(i))
            })
            .collect()
    });

/// The parsed module at `index` of [`GATED_STDLIB_SOURCES`], parsed the
/// first time it is asked for: a caller that needs one module, or only the
/// modules whose text names something, does not parse the other twenty
/// (B-2026-11-09-28). [`GATED_STDLIB_PROGRAMS`] is every one of them.
pub fn gated_stdlib_program(index: usize) -> &'static Program {
    static ONE: LazyLock<Vec<std::sync::OnceLock<Program>>> = LazyLock::new(|| {
        GATED_STDLIB_SOURCES
            .iter()
            .map(|_| std::sync::OnceLock::new())
            .collect()
    });
    ONE[index].get_or_init(|| {
        let (path, src) = GATED_STDLIB_SOURCES[index];
        let parsed = crate::parse_at_offset(src, gated_span_base(index));
        if !parsed.errors.is_empty() {
            let msgs = parsed
                .errors
                .iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join("\n  ");
            panic!(
                "gated baked stdlib module `{}` failed to parse:\n  {}",
                path.join("."),
                msgs
            );
        }
        parsed.program
    })
}

/// The receiver of library method `ty.method` as its source declares it
/// (`BufReader.read_line` takes `ref self`, `BufReader.consume` takes
/// `mut ref self`), or `None` for a name no library impl declares. The
/// environment's method signatures leave the receiver out, so a check that
/// needs it for a type whose impls are not spliced into the program reads it
/// here (B-2026-11-20-32).
pub fn library_method_self_param(ty: &str, method: &str) -> Option<crate::ast::SelfParam> {
    static MODES: LazyLock<HashMap<String, crate::ast::SelfParam>> = LazyLock::new(|| {
        let mut out = HashMap::new();
        let programs = STDLIB_PROGRAMS
            .iter()
            .map(|(_, p)| p)
            .chain(GATED_STDLIB_PROGRAMS.iter().map(|(_, p)| *p));
        for program in programs {
            for item in &program.items {
                let Item::ImplBlock(imp) = item else { continue };
                let TypeKind::Path(path) = &imp.target_type.kind else {
                    continue;
                };
                let Some(head) = path.segments.last() else {
                    continue;
                };
                for it in &imp.items {
                    if let crate::ast::ImplItem::Method(m) = it {
                        if let Some(sp) = &m.self_param {
                            out.entry(format!("{head}.{}", m.name))
                                .or_insert_with(|| sp.clone());
                        }
                    }
                }
            }
        }
        out
    });
    MODES.get(&format!("{ty}.{method}")).cloned()
}

/// Whether library method `ty.method` takes `own self` as its source
/// declares it (`Option.unwrap`, `Vec.into_iter`), or `None` for a name no
/// library impl declares with a receiver. The capture walk reads it to see
/// that a closure calling one on a capture moves the capture
/// (B-2026-11-27-24).
pub fn library_method_self_is_own(ty: &str, method: &str) -> Option<bool> {
    static OWN: LazyLock<HashMap<String, bool>> = LazyLock::new(|| {
        let mut out = HashMap::new();
        let programs = STDLIB_PROGRAMS
            .iter()
            .map(|(_, p)| p)
            .chain(GATED_STDLIB_PROGRAMS.iter().map(|(_, p)| *p));
        for program in programs {
            for item in &program.items {
                let Item::ImplBlock(imp) = item else { continue };
                let TypeKind::Path(path) = &imp.target_type.kind else {
                    continue;
                };
                let Some(head) = path.segments.last() else {
                    continue;
                };
                for it in &imp.items {
                    if let crate::ast::ImplItem::Method(m) = it {
                        if m.self_param.is_some() {
                            out.entry(format!("{head}.{}", m.name))
                                .or_insert(m.self_is_own);
                        }
                    }
                }
            }
        }
        out
    });
    OWN.get(&format!("{ty}.{method}")).copied()
}

/// Where the spans of the [`GATED_STDLIB_SOURCES`] entry at `index` start: a
/// quarter of the address range up, with room for a 16 MiB module each.
pub fn gated_span_base(index: usize) -> usize {
    usize::MAX / 4 + index * (1 << 24)
}

/// Where the spans of the [`STDLIB_SOURCES`] entry at `index` start: half of
/// the address range up, above every gated module, with room for a 16 MiB
/// source each. [`gated_module_at`] finds none of them.
pub fn stdlib_span_base(index: usize) -> usize {
    usize::MAX / 2 + index * (1 << 24)
}

/// Whether the function type at `key` is written `+ CrossTask` (core
/// semantics §6.3). A gated module's items are spliced into the program
/// without the parser's side tables, so a span in one is looked up in that
/// module's own parse (B-2026-11-01-26: `std.time`'s `timeout`).
pub fn marks_cross_task_fn(program: &crate::ast::Program, key: &crate::resolver::SpanKey) -> bool {
    if program.cross_task_fn_types.contains(key) {
        return true;
    }
    let Some(d) = key.0.checked_sub(gated_span_base(0)) else {
        return false;
    };
    // A baked module's span lies above every gated one: asking about it
    // must not parse the gated modules (B-2026-11-09-28).
    if d >> 24 >= GATED_STDLIB_SOURCES.len() {
        return false;
    }
    gated_stdlib_program(d >> 24)
        .cross_task_fn_types
        .contains(key)
}

/// The gated module whose text a span at `offset` lies in, with that
/// module's span base.
pub fn gated_module_at(offset: usize) -> Option<(&'static [&'static str], usize)> {
    let i = offset.checked_sub(gated_span_base(0))? >> 24;
    let (path, src) = GATED_STDLIB_SOURCES.get(i)?;
    let base = gated_span_base(i);
    (offset - base <= src.len()).then_some((*path, base))
}

/// Synthetic-module payloads for the gated stdlib: `(module path, items)`
/// per [`GATED_STDLIB_SOURCES`] entry, with `stdlib_origin = true` flipped
/// on item kinds that carry the flag (same resolver gate bypass
/// [`synthetic_prelude_items`]'s baked splice uses). `build_program_tree`
/// appends one `is_synthetic` module per entry so
/// `import std.web.{Display, ...};` resolves — and nothing else does:
/// these names have no scope-0 registration, which is the entire gating
/// mechanism.
/// Flag every method of a gated-module `impl` block as stdlib-origin, so a
/// `#[compiler_builtin]` method survives the resolver's user-code gate once the
/// block is spliced into a user program. (An `ImplBlock` has no `stdlib_origin`
/// field; its `Function` methods each do — see `resolver::collect::collect_impl`.)
fn mark_impl_methods_stdlib(imp: &mut crate::ast::ImplBlock) {
    for it in &mut imp.items {
        if let crate::ast::ImplItem::Method(m) = it {
            m.stdlib_origin = true;
        }
    }
}

pub fn synthetic_gated_modules() -> Vec<(Vec<String>, Vec<Item>)> {
    GATED_STDLIB_PROGRAMS
        .iter()
        .map(|(path, program)| {
            let items = program
                .items
                .iter()
                .map(|item| {
                    let mut cloned = item.clone();
                    match &mut cloned {
                        Item::Function(f) => f.stdlib_origin = true,
                        Item::StructDef(s) => s.stdlib_origin = true,
                        Item::EnumDef(e) => e.stdlib_origin = true,
                        Item::TraitDef(t) => t.stdlib_origin = true,
                        // An impl block carries no `stdlib_origin` of its own,
                        // but its methods do (the resolver's `#[compiler_builtin]`
                        // gate reads `method.stdlib_origin`). A gated module whose
                        // type has `#[compiler_builtin]` methods (e.g.
                        // `Secret.expose`) needs each method flagged, or the
                        // splice into user code trips E0115.
                        Item::ImplBlock(imp) => mark_impl_methods_stdlib(imp),
                        // `EffectResource` and friends carry no
                        // `stdlib_origin`; nothing to flip.
                        _ => {}
                    }
                    cloned
                })
                .collect();
            (path.clone(), items)
        })
        .collect()
}

/// True if `path` names a baked-stdlib module user code may `import` — a
/// gated module ([`GATED_STDLIB_SOURCES`]: `std.web`, `std.autograd`, …) or
/// the prelude ([`PRELUDE_PATH_SEGMENTS`]: `std.prelude`). This is the whole
/// compile-time-known set of importable `std.*` module *paths*; every other
/// `std.*` name is either a prelude-global item that needs no import (the
/// `Stats` / `Base64` types) or a typo (`std.math`). Mirrors the module paths
/// the multi-file tree builder seeds into `ProgramTree.graph.by_path`
/// (`std.prelude` + [`synthetic_gated_modules`]), so single-file and tree mode
/// agree on which `std.*` imports resolve.
/// B-2026-07-31-1 — is `name` declared as a nominal type (struct / enum /
/// distinct type) in the baked stdlib sources (`runtime/stdlib/*.kara`,
/// `STDLIB_PROGRAMS`)? Such a type's method surface is EXHAUSTIVELY defined by
/// the `impl` blocks in those sources, so an unknown method on it is a real
/// `NoMethodFound`, not the historical silent prelude fall-through.
///
/// The `defining_stdlib_origin` flag on `StructInfo`/`EnumInfo` cannot answer
/// this — `STDLIB_PROGRAMS` items carry `stdlib_origin = false` at parse time
/// (only the resolver-stub splice sets it), so `File` reads the same `false` a
/// user struct does. Scanning the baked programs by name is authoritative.
///
/// Cold path: consulted only when a method already failed to resolve, and only
/// on a prelude-named receiver.
pub fn is_baked_stdlib_nominal_type(name: &str) -> bool {
    STDLIB_PROGRAMS.iter().any(|(_, program)| {
        program.items.iter().any(|item| match item {
            Item::StructDef(s) => s.name == name,
            Item::EnumDef(e) => e.name == name,
            Item::DistinctType(d) => d.name == name,
            _ => false,
        })
    })
}

pub fn is_importable_stdlib_module(path: &[String]) -> bool {
    let eq = |segs: &[&str]| {
        segs.len() == path.len() && segs.iter().zip(path).all(|(a, b)| *a == b.as_str())
    };
    eq(PRELUDE_PATH_SEGMENTS) || GATED_STDLIB_SOURCES.iter().any(|(p, _)| eq(p))
}

/// Whether `path` is a gated library module (`std.path`), whose items are
/// imported by name or by `*`.
pub fn is_gated_stdlib_module(path: &[String]) -> bool {
    GATED_STDLIB_SOURCES
        .iter()
        .any(|(p, _)| p.len() == path.len() && p.iter().zip(path).all(|(a, b)| *a == b.as_str()))
}

/// Display names of the importable `std.*` modules, for a resolver
/// "did you mean" suggestion. Gated modules in source order, prelude last.
pub fn importable_stdlib_module_names() -> Vec<String> {
    GATED_STDLIB_SOURCES
        .iter()
        .map(|(p, _)| p.join("."))
        .chain(std::iter::once(PRELUDE_PATH_SEGMENTS.join(".")))
        .chain(LIBRARY_GLOBAL_MODULES.iter().map(|(p, _, _)| p.join(".")))
        .collect()
}

/// Resolve one import declaration against the gated baked stdlib: if
/// `path` names a [`GATED_STDLIB_SOURCES`] module, return a real `Item`
/// clone (stdlib_origin = true, alias applied) for every brace-listed
/// name that module defines. Returns `None` when `path` is not a gated
/// module; names the module does not define are silently skipped (the
/// caller's normal unknown-item handling owns that diagnostic).
///
/// Two pipelines splice these clones into the program they compile:
///
///  - **Single-file** (`Pipeline::resolve`): there is no `ProgramTree`,
///    so without expansion a gated import binds blindly and the first
///    *use* ICEs in the interpreter ("variable 'fetch' not found") or
///    falls over in codegen. Expansion replaces the import binding with
///    the real declarations.
///  - **Project codegen** (`run_multi_file_codegen`): synthetic modules
///    are skipped when concatenating the super-program, so an imported
///    `fetch` resolves and typechecks per-module (the typechecker
///    chases the tree) but its body never reaches codegen. The
///    concatenation appends the expansion of every gated import found
///    in user modules.
///
/// Alias rename (`import std.web.Display as Screen;`) clones the item
/// under the alias. For effect resources this matches project-mode
/// semantics today: effect sets identify resources by the *clause
/// string*, so `writes(Screen)` is the string "Screen" in either mode.
/// Every public function, type, trait and effect resource of the gated
/// module at `path`, as import items: what `import <path>.*;` names. `None`
/// when `path` is not a gated module.
pub fn gated_module_public_items(path: &[String], span: Span) -> Option<Vec<ImportItem>> {
    let (_, program) = GATED_STDLIB_PROGRAMS
        .iter()
        .find(|(p, _)| p.as_slice() == path)?;
    Some(
        program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Function(f) if f.is_pub => Some(f.name.clone()),
                Item::StructDef(s) if s.is_pub => Some(s.name.clone()),
                Item::EnumDef(e) if e.is_pub => Some(e.name.clone()),
                Item::TraitDef(t) if t.is_pub => Some(t.name.clone()),
                Item::EffectResource(r) => Some(r.name.clone()),
                _ => None,
            })
            .map(|name| ImportItem {
                span,
                name,
                alias: None,
            })
            .collect(),
    )
}

/// Whether the gated module at `path` has an item `name` that an import
/// splices (the items [`gated_items_for_import`] matches).
pub fn gated_module_defines(path: &[String], name: &str) -> bool {
    GATED_STDLIB_PROGRAMS
        .iter()
        .find(|(p, _)| p.as_slice() == path)
        .is_some_and(|(_, program)| {
            program.items.iter().any(|item| match item {
                Item::Function(f) => f.name == name,
                Item::StructDef(s) => s.name == name,
                Item::EnumDef(e) => e.name == name,
                Item::TraitDef(t) => t.name == name,
                Item::EffectResource(r) => r.name == name,
                _ => false,
            })
        })
}

/// The one gated module whose public struct, enum or trait is `name`, as its
/// dotted path (`std.pool` for `Pool`): what a program that names the type
/// without importing it imports (B-2026-11-16-187). `None` when no module, or
/// more than one, defines it. Only the modules whose text spells `name` are
/// parsed.
pub fn gated_module_defining_type(name: &str) -> Option<String> {
    let mut found: Vec<&[&str]> = Vec::new();
    for (i, (path, src)) in GATED_STDLIB_SOURCES.iter().enumerate() {
        if !src.contains(name) {
            continue;
        }
        let defines = gated_stdlib_program(i).items.iter().any(|item| match item {
            Item::StructDef(s) => s.is_pub && s.name == name,
            Item::EnumDef(e) => e.is_pub && e.name == name,
            Item::TraitDef(t) => t.is_pub && t.name == name,
            _ => false,
        });
        if defines {
            found.push(path);
        }
    }
    // Two modules defining one name is a general module and a target's
    // copy of it (`std.time` and `std.web.time` both define `Duration`):
    // the shorter path is the one to name, and a tie names neither
    // (B-2026-12-02-209).
    let shortest = found.iter().map(|p| p.len()).min()?;
    let mut at = found.into_iter().filter(|p| p.len() == shortest);
    let path = at.next()?;
    at.next().is_none().then(|| path.join("."))
}

/// Whether the gated module at `path` defines a trait `name`: one an import
/// may not rename yet (B-2026-10-27-23).
pub fn gated_module_trait(path: &[String], name: &str) -> bool {
    GATED_STDLIB_PROGRAMS
        .iter()
        .find(|(p, _)| p.as_slice() == path)
        .is_some_and(|(_, program)| {
            program
                .items
                .iter()
                .any(|item| matches!(item, Item::TraitDef(t) if t.name == name))
        })
}

/// Why `import <path>.{name}` from the gated module at `path` does not
/// resolve, once [`expand_gated_stdlib_imports`] has spliced every name the
/// module defines: the message, and the name to write instead when one is
/// close. A name another gated module defines points there (`sha1` is in
/// `std.crypto.legacy`, not `std.crypto.sha2`) (B-2026-10-21-7).
pub fn gated_module_item_error(path: &[String], name: &str) -> (String, Option<String>) {
    let module = path.join(".");
    let mut message = format!("unknown item `{name}` in module `{module}`");
    let homes: Vec<String> = GATED_STDLIB_PROGRAMS
        .iter()
        .filter(|(p, _)| p.as_slice() != path)
        .filter(|(p, _)| {
            gated_module_public_items(p, Span::default())
                .is_some_and(|items| items.iter().any(|ii| ii.name == name))
        })
        .map(|(p, _)| p.join("."))
        .collect();
    if let Some(home) = homes.first() {
        message.push_str(&format!(
            "; `{name}` is in `{home}`: `import {home}.{{{name}}};`"
        ));
        return (message, None);
    }
    let names: Vec<String> = gated_module_public_items(path, Span::default())
        .unwrap_or_default()
        .into_iter()
        .map(|ii| ii.name)
        .collect();
    let candidates: Vec<&str> = names.iter().map(String::as_str).collect();
    let suggestion = crate::edit_distance::suggest_similar(name, &candidates);
    if let Some(s) = &suggestion {
        message.push_str(&format!(", did you mean `{s}`?"));
    } else if !names.is_empty() && names.len() <= 10 {
        message.push_str(&format!("; available: {}", names.join(", ")));
    }
    (message, suggestion)
}

pub fn gated_items_for_import(path: &[String], items: &[ImportItem]) -> Option<Vec<Item>> {
    let (_, program) = GATED_STDLIB_PROGRAMS
        .iter()
        .find(|(p, _)| p.as_slice() == path)?;
    let mut out = Vec::new();
    // Original (pre-alias) names of struct/enum items spliced un-aliased,
    // so their `impl` blocks can be auto-spliced below.
    let mut spliced_type_names: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    // A renamed struct or enum (`{Level as L}`) is spliced under its own
    // name, which the module's functions and impls spell, and the new name
    // is a type alias of it: one type, two names (B-2026-10-27-23). Spliced
    // under the new name, the module's `Level` was a second, distinct type.
    let mut type_aliases: Vec<Item> = Vec::new();
    let mut aliased_types: std::collections::HashSet<String> = std::collections::HashSet::new();
    for ii in items {
        let found = program.items.iter().find(|item| match item {
            Item::Function(f) => f.name == ii.name,
            Item::StructDef(s) => s.name == ii.name,
            Item::EnumDef(e) => e.name == ii.name,
            Item::TraitDef(t) => t.name == ii.name,
            Item::EffectResource(r) => r.name == ii.name,
            _ => false,
        });
        let Some(found) = found else { continue };
        // A renamed trait is refused at resolve (`gated_module_trait`): a
        // trait has no alias form, so it would be a second trait.
        if ii.alias.is_some() && matches!(found, Item::TraitDef(_)) {
            continue;
        }
        if let (Some(alias), Item::StructDef(_) | Item::EnumDef(_)) = (&ii.alias, found) {
            aliased_types.insert(ii.name.clone());
            type_aliases.push(type_alias_of(alias, found, ii.span));
        }
        if ii.alias.is_none() || aliased_types.contains(&ii.name) {
            match found {
                Item::StructDef(s) => {
                    spliced_type_names.insert(s.name.clone());
                }
                Item::EnumDef(e) => {
                    spliced_type_names.insert(e.name.clone());
                }
                _ => {}
            }
        }
        let mut cloned = found.clone();
        let bound = match &ii.alias {
            Some(alias) if !aliased_types.contains(&ii.name) => alias,
            _ => &ii.name,
        };
        match &mut cloned {
            Item::Function(f) => {
                f.stdlib_origin = true;
                f.name = bound.clone();
            }
            Item::StructDef(s) => {
                s.stdlib_origin = true;
                s.name = bound.clone();
            }
            Item::EnumDef(e) => {
                e.stdlib_origin = true;
                e.name = bound.clone();
            }
            Item::TraitDef(t) => {
                t.stdlib_origin = true;
                t.name = bound.clone();
            }
            Item::EffectResource(r) => {
                // Alias-renamed host resources keep canonical provenance
                // so the target gate keys its provided-resource table on
                // the real name — `import std.web.Display as Screen;`
                // must not let `writes(Screen)` evade the Display gate.
                if r.canonical_host_name.is_none() && *bound != r.name {
                    r.canonical_host_name = Some(r.name.clone());
                }
                r.name = bound.clone();
            }
            _ => {}
        }
        out.push(cloned);
    }

    // The module's own functions and types that the spliced items name are
    // spliced too, under their own names, so a function may call a helper
    // or build a type the import did not list (`sha256` running `Sha256`).
    // Names are read off the items' source text, which over-includes at
    // worst; the loop runs to a fixed point.
    let (src, base) = GATED_STDLIB_SOURCES
        .iter()
        .enumerate()
        .find(|(_, (p, _))| p.len() == path.len() && p.iter().zip(path).all(|(a, b)| *a == b))
        .map(|(i, (_, s))| (*s, gated_span_base(i)))
        .unwrap_or(("", 0));
    let module_item_name = |item: &Item| -> Option<String> {
        match item {
            Item::Function(f) => Some(f.name.clone()),
            Item::StructDef(s) => Some(s.name.clone()),
            Item::EnumDef(e) => Some(e.name.clone()),
            Item::TraitDef(t) => Some(t.name.clone()),
            _ => None,
        }
    };
    let mut included: std::collections::HashSet<String> = items
        .iter()
        .filter(|ii| ii.alias.is_none() || aliased_types.contains(&ii.name))
        .map(|ii| ii.name.clone())
        .collect();
    // An aliased item names its own original name in its source text; that is
    // the item itself, not a helper to splice beside it under the old name.
    let aliased_from: std::collections::HashMap<&String, &String> = items
        .iter()
        .filter(|ii| !aliased_types.contains(&ii.name))
        .filter_map(|ii| ii.alias.as_ref().map(|a| (a, &ii.name)))
        .collect();
    let mut helpers: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut pending: Vec<Item> = out.clone();
    for item in &program.items {
        if let Item::ImplBlock(imp) = item {
            let target = match &imp.target_type.kind {
                crate::ast::TypeKind::Path(p) => p.segments.last().cloned(),
                _ => None,
            };
            if target.is_some_and(|t| spliced_type_names.contains(&t)) {
                pending.push(item.clone());
            }
        }
    }
    while let Some(item) = pending.pop() {
        let own = module_item_name(&item).and_then(|n| aliased_from.get(&n).map(|o| (*o).clone()));
        for name in names_in_item_source(&item, src, base) {
            if own.as_ref() == Some(&name) || !included.insert(name.clone()) {
                continue;
            }
            let Some(found) = program
                .items
                .iter()
                .find(|it| module_item_name(it).as_deref() == Some(name.as_str()))
            else {
                continue;
            };
            let mut cloned = found.clone();
            match &mut cloned {
                Item::Function(f) => {
                    f.stdlib_origin = true;
                    helpers.insert(f.name.clone());
                }
                Item::StructDef(s) => {
                    s.stdlib_origin = true;
                    spliced_type_names.insert(s.name.clone());
                }
                Item::EnumDef(e) => {
                    e.stdlib_origin = true;
                    spliced_type_names.insert(e.name.clone());
                }
                Item::TraitDef(t) => t.stdlib_origin = true,
                _ => {}
            }
            if matches!(cloned, Item::StructDef(_) | Item::EnumDef(_)) {
                for imp_item in &program.items {
                    if let Item::ImplBlock(imp) = imp_item {
                        if matches!(&imp.target_type.kind,
                            crate::ast::TypeKind::Path(p) if p.segments.last() == Some(&name))
                        {
                            pending.push(imp_item.clone());
                        }
                    }
                }
            }
            pending.push(cloned.clone());
            out.push(cloned);
        }
    }

    // Auto-splice `impl` blocks for the struct/enum types spliced above.
    // A gated module's type (`std.web.time.Duration`) carries its methods
    // in an `impl Duration { ... }` block, which is not itself a
    // brace-listable name — without this, `Duration.ms(..)` / `.as_ms()`
    // resolve to "no associated function". Only un-aliased types are
    // covered (an `import ... as Alias` would need the impl's target
    // rewritten too — out of scope; no gated aliased-type-with-impl exists
    // at v1). Matches on the impl target's last path segment, mirroring
    // `codegen::helpers::impl_target_name`.
    if !spliced_type_names.is_empty() {
        for item in &program.items {
            if let Item::ImplBlock(imp) = item {
                let target = match &imp.target_type.kind {
                    crate::ast::TypeKind::Path(p) => p.segments.last().cloned(),
                    _ => None,
                };
                if target
                    .as_deref()
                    .is_some_and(|t| spliced_type_names.contains(t))
                {
                    // Flag the impl's methods stdlib-origin so a
                    // `#[compiler_builtin]` method (e.g. `Secret.expose`) is
                    // exempt from the resolver's user-code gate after splicing.
                    let mut cloned = item.clone();
                    if let Item::ImplBlock(imp) = &mut cloned {
                        mark_impl_methods_stdlib(imp);
                    }
                    out.push(cloned);
                }
            }
        }
    }

    // Auto-splice the gated module's OWN effect-resource declarations that
    // the spliced functions reference. A gated stdlib producer like
    // `std.web.time.after` declares `with writes(Timer)`, but a user who
    // writes `import std.web.time.{after};` does not (and should not have
    // to) also import `Timer` — yet `after`'s effect clause must still
    // resolve. Pulling the referenced resource in from the same module
    // keeps it gated (a program importing nothing from this module never
    // sees it) while making the producer self-contained. Only *referenced*
    // resources are spliced — sibling resources (e.g. `Storage`/`Console`
    // when only a `Timer` producer is imported) stay out of scope, so the
    // gating test in `tests/module_graph.rs` is unaffected. Cross-import
    // duplicates (the resource imported explicitly *and* via a producer)
    // are deduped by the callers (`expand_gated_stdlib_imports` /
    // project-mode concatenation), which key on the resource name.
    let mut present: std::collections::HashSet<String> = out
        .iter()
        .filter_map(|it| match it {
            Item::EffectResource(r) => Some(r.name.clone()),
            _ => None,
        })
        .collect();
    let referenced: Vec<String> = out
        .iter()
        .filter_map(|it| match it {
            Item::Function(f) => f.effects.as_ref(),
            _ => None,
        })
        .flat_map(|effects| effects.items.iter())
        .filter_map(|ei| match ei {
            crate::ast::EffectItem::Verb(v) => Some(v),
            _ => None,
        })
        .flat_map(|v| v.resources.iter())
        .filter_map(|res| res.path.last().cloned())
        .collect();
    for name in referenced {
        if !present.insert(name.clone()) {
            continue;
        }
        if let Some(decl) = program
            .items
            .iter()
            .find(|it| matches!(it, Item::EffectResource(r) if r.name == name))
        {
            out.push(decl.clone());
        }
    }

    // A helper function the import did not list stays private to its module
    // (design.md § Visibility): it is spliced under a name no program can
    // write, so a program's own `uuid_hex` does not meet `std.uuid`'s
    // (B-2026-10-18-54). The name keeps the helper's own as its prefix, for
    // diagnostics.
    if !helpers.is_empty() {
        let renames: HashMap<String, String> = helpers
            .into_iter()
            .map(|h| {
                let private = format!("{h}${}", path.join("_"));
                (h, private)
            })
            .collect();
        for item in &mut out {
            if let Item::Function(f) = item {
                if let Some(private) = renames.get(&f.name) {
                    f.name = private.clone();
                }
            }
            crate::span_visitor::walk_item_mut_with(item, &mut RenameCallees(&renames));
        }
    }

    out.extend(type_aliases);

    // What the module imports from another gated module (`std.pool`'s
    // `import std.time.{Duration};`) is spliced beside it, as an item the
    // import did not list: the program need not import it too, and its own
    // item of that name does not meet it (`privatize_unlisted_types`).
    if !out.is_empty() {
        for item in &program.items {
            let Item::Import(imp) = item else { continue };
            if let Some(nested) = gated_items_for_import(&imp.path, &imp.items) {
                out.extend(nested);
            }
        }
    }

    Some(out)
}

/// `type Alias[T..] = Type[T..];` for an import that renames a module's
/// struct or enum (`import std.log.{Level as L}`).
fn type_alias_of(alias: &str, ty: &Item, span: Span) -> Item {
    let (name, generic_params) = match ty {
        Item::StructDef(s) => (&s.name, &s.generic_params),
        Item::EnumDef(e) => (&e.name, &e.generic_params),
        _ => unreachable!("only a struct or enum is aliased"),
    };
    let generic_args = generic_params.as_ref().map(|g| {
        g.params
            .iter()
            .map(|p| {
                crate::ast::GenericArg::Type(crate::ast::TypeExpr {
                    kind: crate::ast::TypeKind::Path(crate::ast::PathExpr {
                        segments: vec![p.name.clone()],
                        generic_args: None,
                        effect_args: None,
                        span,
                    }),
                    span,
                })
            })
            .collect()
    });
    Item::TypeAlias(crate::ast::TypeAliasDef {
        span,
        attributes: Vec::new(),
        doc_comment: None,
        is_pub: false,
        is_private: false,
        name: alias.to_string(),
        generic_params: generic_params.clone(),
        ty: crate::ast::TypeExpr {
            kind: crate::ast::TypeKind::Path(crate::ast::PathExpr {
                segments: vec![name.clone()],
                generic_args,
                effect_args: None,
                span,
            }),
            span,
        },
        refinement: None,
        deprecation: None,
        unstable: None,
        lint_overrides: Vec::new(),
    })
}

/// A module type the import did not list (`std.time`'s `Duration`, reached
/// through `sleep`) stays private to its module (design.md § Visibility):
/// when the program declares an item of the same name, the module's type
/// is renamed to a name no program can write, together with every use of
/// it in the spliced items, so the two do not meet (B-2026-10-19-10). The
/// name is the type's own, then `$` and the module path joined by `$`, which
/// [`display_private_names`] shows as `std.time.Duration`. A type with no
/// such collision keeps its name, so nothing else about the splice changes.
fn privatize_unlisted_types(
    expansion: &mut [Item],
    path: &[String],
    listed: &[ImportItem],
    own_names: &std::collections::HashSet<String>,
) {
    let renames: HashMap<String, String> = expansion
        .iter()
        .filter_map(|item| match item {
            Item::StructDef(s) if s.stdlib_origin => Some(&s.name),
            Item::EnumDef(e) if e.stdlib_origin => Some(&e.name),
            _ => None,
        })
        .filter(|name| own_names.contains(*name))
        .filter(|name| {
            !listed
                .iter()
                .any(|ii| ii.alias.as_ref().unwrap_or(&ii.name) == *name)
        })
        // No `.` in the name: a unit variant pattern is its dotted path in
        // one string (`Duration$std$time.Zero`), split at the first `.`.
        .map(|name| (name.clone(), format!("{name}${}", path.join("$"))))
        .collect();
    if renames.is_empty() {
        return;
    }
    for item in expansion.iter_mut() {
        match item {
            Item::StructDef(s) => {
                if let Some(private) = renames.get(&s.name) {
                    s.name = private.clone();
                }
            }
            Item::EnumDef(e) => {
                if let Some(private) = renames.get(&e.name) {
                    e.name = private.clone();
                }
            }
            _ => {}
        }
        crate::span_visitor::walk_item_mut_with(item, &mut RenameTypes(&renames));
    }
}

/// Renames the uses of the types in its map: type expressions, struct
/// literals and patterns, and a path or name that starts with the type
/// (`Duration.ms(5)`, `DecodeError.BadLength`).
struct RenameTypes<'a>(&'a HashMap<String, String>);

impl RenameTypes<'_> {
    fn head(&self, segments: &mut [String]) {
        if let Some(private) = segments.first().and_then(|s| self.0.get(s)) {
            segments[0] = private.clone();
        }
    }
}

impl crate::span_visitor::MutVisitor for RenameTypes<'_> {
    fn span(&mut self, _: &mut Span) {}

    fn type_expr(&mut self, t: &mut crate::ast::TypeExpr) {
        if let crate::ast::TypeKind::Path(p) = &mut t.kind {
            self.head(&mut p.segments);
        }
    }

    fn expr(&mut self, e: &mut crate::ast::Expr) {
        match &mut e.kind {
            crate::ast::ExprKind::Identifier(name) => {
                if let Some(private) = self.0.get(name) {
                    *name = private.clone();
                }
            }
            crate::ast::ExprKind::Path { segments, .. }
            | crate::ast::ExprKind::StructLiteral { path: segments, .. } => self.head(segments),
            _ => {}
        }
    }

    fn pattern(&mut self, p: &mut crate::ast::Pattern) {
        match &mut p.kind {
            crate::ast::PatternKind::Struct { path, .. }
            | crate::ast::PatternKind::TupleVariant { path, .. } => self.head(path),
            // A unit variant parses as a binding of its dotted path
            // (`Level.Debug`).
            crate::ast::PatternKind::Binding(name) => {
                if let Some((ty, variant)) = name.split_once('.') {
                    if let Some(private) = self.0.get(ty) {
                        *name = format!("{private}.{variant}");
                    }
                }
            }
            _ => {}
        }
    }
}

/// A diagnostic's text with each private module type
/// ([`privatize_unlisted_types`]) shown by its path: `Duration$std$time`
/// reads `std.time.Duration`.
pub fn display_private_names(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('$') {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        let before = &rest[..at];
        let name_start = before
            .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
            .map_or(0, |i| i + 1);
        let after = &rest[at + 1..];
        let module_len = after
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
            .unwrap_or(after.len());
        let module = &after[..module_len];
        let name = &before[name_start..];
        if name.is_empty() || !module.contains('$') {
            out.push_str(&rest[..=at]);
            rest = after;
            continue;
        }
        out.push_str(&before[..name_start]);
        out.push_str(&module.replace('$', "."));
        out.push('.');
        out.push_str(name);
        rest = &after[module.len()..];
    }
    out.push_str(rest);
    std::borrow::Cow::Owned(out)
}

/// Renames the bare references to the functions in its map: `uuid_hex(x)`
/// and `uuid_hex` used as a value. A method call names its method by string
/// and is left alone.
struct RenameCallees<'a>(&'a HashMap<String, String>);

impl crate::span_visitor::MutVisitor for RenameCallees<'_> {
    fn span(&mut self, _: &mut Span) {}

    fn expr(&mut self, e: &mut crate::ast::Expr) {
        match &mut e.kind {
            crate::ast::ExprKind::Identifier(name) => {
                if let Some(private) = self.0.get(name) {
                    *name = private.clone();
                }
            }
            crate::ast::ExprKind::Path { segments, .. } if segments.len() == 1 => {
                if let Some(private) = self.0.get(&segments[0]) {
                    segments[0] = private.clone();
                }
            }
            _ => {}
        }
    }
}

/// Whether a gated `std.*` module declares a struct or enum named `name`.
pub fn is_gated_module_type(name: &str) -> bool {
    GATED_STDLIB_PROGRAMS.iter().any(|(_, program)| {
        program.items.iter().any(|it| match it {
            Item::StructDef(s) => s.name == name,
            Item::EnumDef(e) => e.name == name,
            _ => false,
        })
    })
}

/// The identifiers in `item`'s source text, read from the extent of its
/// spans within `src` (its module's source, whose spans start at `base`).
fn names_in_item_source(item: &Item, src: &str, base: usize) -> Vec<String> {
    let (mut lo, mut hi) = (usize::MAX, 0);
    crate::span_visitor::visit_item_spans(item, &mut |sp| {
        lo = lo.min(sp.offset.saturating_sub(base));
        hi = hi.max((sp.offset + sp.length).saturating_sub(base));
    });
    let Some(text) = src.get(lo..hi.min(src.len())) else {
        return Vec::new();
    };
    crate::tokenize(text)
        .into_iter()
        .filter_map(|t| match t.token {
            crate::token::Token::Identifier { name, .. } => Some(name),
            _ => None,
        })
        .collect()
}

/// Removes the second and later copies of a library item that several
/// gated imports spliced (a helper both name, or a type imported by one and
/// reached by another's function): functions and types by name, `impl`
/// blocks by their source position and target.
pub fn dedup_spliced_items(items: &mut Vec<Item>) {
    let mut seen: std::collections::HashSet<(u8, String)> = std::collections::HashSet::new();
    items.retain(|it| {
        let key = match it {
            Item::Function(f) if f.stdlib_origin => (0, f.name.clone()),
            Item::StructDef(s) if s.stdlib_origin => (1, s.name.clone()),
            Item::EnumDef(e) if e.stdlib_origin => (1, e.name.clone()),
            Item::TraitDef(t) if t.stdlib_origin => (1, t.name.clone()),
            Item::ImplBlock(b)
                if b.items
                    .iter()
                    .any(|m| matches!(m, crate::ast::ImplItem::Method(m) if m.stdlib_origin)) =>
            {
                // The offset alone is relative to its own module, so two
                // modules' impls can share one; the target type and trait
                // tell them apart.
                (
                    2,
                    format!("{}|{:?}|{:?}", b.span.offset, b.target_type, b.trait_name),
                )
            }
            _ => return true,
        };
        seen.insert(key)
    });
}

/// Single-file-mode gated-import expansion (see
/// [`gated_items_for_import`]). Rewrites `program` in place: every
/// import of a gated stdlib module is replaced by the real items it
/// names; import items the gated module does NOT define are left in
/// the import declaration so the resolver's blind-bind path keeps
/// owning that (pre-existing) behaviour.
/// The library modules of docs/library/README.md whose items the
/// implementation keeps as globals rather than as gated modules, each with
/// the items that exist and those the spec names that are not implemented
/// yet (B-2026-10-14-48). `import std.sync.{TaskGroup}` names the global, so
/// the import binds nothing new and is dropped before resolution; any other
/// item stays for the resolver to report (`library_module_item_error`).
pub const LIBRARY_GLOBAL_MODULES: &[(&[&str], &[&str], &[&str])] = &[
    (
        &["std", "sync"],
        &[
            "Sender",
            "Receiver",
            "SendError",
            // `recv_timeout` / `send_timeout`'s errors, defined in
            // runtime/stdlib/source/sync.kara (B-2026-11-07-21).
            "RecvTimeoutError",
            "SendTimeoutError",
            "TaskGroup",
            "IsolatingGroup",
            "TaskFailed",
            "TaskHandle",
            "Mutex",
            "Atomic",
            "Channel",
            "BoundedChannel",
            "channel",
            "MutexGuard",
            // The review's prelude ruling (2026-11-26): library/README.md
            // § The prelude does not list these, so they are imported.
            "Semaphore",
            "SemaphoreError",
            "MemoryOrdering",
            "RateLimiter",
            "OnFull",
            "ChannelError",
            // Experimental: the module-level cells (deferred.md § systems).
            "OnceLock",
            "OnceCell",
            "AlreadySetError",
            "LazyLock",
        ],
        &[],
    ),
    (
        &["std", "time"],
        &["Clock", "sleep_ms", "ClockProvider"],
        &[],
    ),
    (&["std", "env"], &["EnvProvider"], &[]),
    (&["std", "random"], &["RandomProvider"], &[]),
    (&["std", "cmp"], &["F32", "F64", "F16", "Bf16"], &[]),
    (
        &["std", "arena"],
        &["Arena", "ArenaRef", "ArenaCheckpoint"],
        &[],
    ),
    (&["std", "intern"], &["Symbol", "Interner"], &[]),
    // Experimental modules (docs/library/README.md): the tracks deferred.md
    // keeps after v1, importable in 0.8 as they are implemented.
    (&["std", "simd"], &["Vector"], &[]),
    (&["std", "gpu"], &["GpuBuffer"], &[]),
    (
        &["std", "embedded"],
        // `VolatileCell` is deferred (library_imports::DEFERRED_LIBRARY_NAMES).
        &["CriticalSectionGuard"],
        &[],
    ),
    (
        &["std", "tracing"],
        &[
            "Span",
            "LogEvent",
            "SpanField",
            "NoOpExporter",
            "StdoutExporter",
            "Log",
        ],
        &[],
    ),
    (&["std", "protobuf"], &["ProtoBuf", "ProtoReader"], &[]),
    (
        &["std", "runtime"],
        &["Runtime", "ParBlockInfo", "TaskInfo", "WaitTarget"],
        &[],
    ),
    (
        &["std", "io"],
        &[
            "File",
            "OpenOptions",
            "SeekFrom",
            "BufReader",
            "BufWriter",
            "Metadata",
            "LinesIter",
            "StdinLines",
            "StdoutProvider",
            "StderrProvider",
            "StdinProvider",
            "FileSystemProvider",
        ],
        &[],
    ),
    (
        &["std", "net"],
        &[
            "TcpListener",
            "TcpStream",
            "TcpError",
            "UdpSocket",
            "NetError",
            "TlsListener",
            "TlsStream",
            "TlsFailure",
            "WebSocket",
            "WsMessage",
            // HTTP and TLS: io.md § Networking puts the servers and the
            // client in `std.net`.
            "Client",
            "Request",
            "RequestBuilder",
            "Response",
            "HttpError",
            "Server",
            "TlsConfig",
            "TlsError",
        ],
        &[],
    ),
    (
        &["std", "hash"],
        &[
            "Hasher",
            "BuildHasher",
            "SipHash13BuildHasher",
            "FxBuildHasher",
            "SipHash13Hasher",
            "FxHasher",
            "StableHash",
            "Identity",
        ],
        &[],
    ),
    (&["std", "iter"], &["DoubleEndedIterator", "Extend"], &[]),
    // B-2026-10-21-56: a program imports these before it uses them
    // (`crate::library_imports`).
    (
        &["std", "regex"],
        &["Regex", "Match", "Captures", "RegexSplit", "RegexError"],
        &[],
    ),
    (&["std", "json"], &["Json", "JsonError"], &[]),
    // deferred.md § std.cli (B-2026-11-08-29).
    (
        &["std", "cli"],
        &[
            "Parser",
            "Arg",
            "Args",
            "CliError",
            "Subcommand",
            "SubcommandResult",
            "ArgEntry",
            "FlagEntry",
            "ParsedValue",
        ],
        &[],
    ),
    (
        &["std", "process"],
        &[
            "Command",
            "Stdio",
            "Child",
            "ChildStdout",
            "ChildStderr",
            "ChildStdin",
            "ExitStatus",
            "Output",
        ],
        &[],
    ),
];

/// Whether `item` is the plain `import std.mem;`.
fn is_std_mem_import(item: &Item) -> bool {
    let Item::Import(imp) = item else {
        return false;
    };
    let plain = |it: &crate::ast::ImportItem| it.name == "mem" && it.alias.is_none();
    !imp.is_wildcard
        && match (imp.path.as_slice(), imp.items.as_slice()) {
            ([std], [it]) => std == "std" && plain(it),
            ([std, mem], []) => std == "std" && mem == "mem",
            _ => false,
        }
}

/// The [`LIBRARY_GLOBAL_MODULES`] entry for `path`: its implemented and its
/// specified-only items.
pub fn library_global_module(
    path: &[String],
) -> Option<(&'static [&'static str], &'static [&'static str])> {
    LIBRARY_GLOBAL_MODULES
        .iter()
        .find(|(p, _, _)| {
            p.len() == path.len() && p.iter().zip(path).all(|(a, b)| *a == b.as_str())
        })
        .map(|(_, have, spec)| (*have, *spec))
}

/// Why `import <path>.{name as alias}` from a [`LIBRARY_GLOBAL_MODULES`]
/// module does not resolve, or `None` when it does (the import is dropped).
pub fn library_module_item_error(
    path: &[String],
    name: &str,
    alias: Option<&str>,
) -> Option<String> {
    let (have, spec) = library_global_module(path)?;
    let module = path.join(".");
    if have.contains(&name) {
        // An alias is the global under another name (`alias_library_globals`)
        // unless the file gives that name to something else as well: an item,
        // a generic parameter or a second import. Which uses mean which is
        // then not determined, so the help names the choices and carries no
        // edit (B-2026-11-23-14).
        return alias.map(|a| {
            format!(
                "`{module}.{name}` cannot be imported as `{a}`: this file also gives `{a}` \
                 to an item, a generic parameter or another import, so which uses of `{a}` \
                 mean `{name}` is not determined; import it as `{name}` and write `{name}` \
                 at those uses, or import it under a name the file does not use"
            )
        });
    }
    if spec.contains(&name) {
        return Some(format!(
            "`{module}.{name}` is in the library spec (docs/library) but not implemented yet"
        ));
    }
    let mut msg = format!("`{module}` has no item `{name}`");
    let names: Vec<&str> = have.iter().chain(spec.iter()).copied().collect();
    if let Some(s) = crate::edit_distance::suggest_similar(name, &names) {
        msg.push_str(&format!(", did you mean `{s}`?"));
    }
    Some(msg)
}

/// `import std.io.{File as F};` names the global `File` as `F` (design.md
/// § Imports): every use of `F` the program writes, where no local of that
/// name is in scope, is rewritten to `File`, and the item dropped, as a
/// flattened package module's aliased import is (`crate::import_alias`;
/// B-2026-11-23-14). An alias the program declares a name of its own by,
/// or gives two globals, stays for the resolver to report.
pub(crate) fn alias_library_globals(program: &mut Program) {
    // The library appended after the program is not the program's to rename
    // in (its `F` is a generic parameter of its own).
    let user = program.library_start.map_or(program.items.len(), |at| {
        program
            .items
            .iter()
            .position(|item| item.span().offset >= at)
            .unwrap_or(program.items.len())
    });
    let mut declared = crate::import_alias::declared_names(&program.items[..user]);
    // A generic parameter of the alias's name hides it where it is in scope;
    // the import stays for the resolver to report instead.
    generic_param_names(&program.items[..user], &mut declared);
    let mut subst: HashMap<String, crate::ast::TypeExpr> = HashMap::new();
    let mut taken: std::collections::HashSet<String> = std::collections::HashSet::new();
    for item in &program.items {
        let Item::Import(imp) = item else { continue };
        if library_global_module(&imp.path).is_none() {
            continue;
        }
        for ii in &imp.items {
            if let Some(a) = &ii.alias {
                if !taken.insert(a.clone()) {
                    subst.insert(a.clone(), alias_target(&ii.name, ii.span));
                }
            }
        }
    }
    // An alias two items give is reported, not rewritten.
    let twice: Vec<String> = subst.keys().cloned().collect();
    subst.clear();
    for item in &mut program.items {
        let Item::Import(imp) = item else { continue };
        let Some((have, _)) = library_global_module(&imp.path) else {
            continue;
        };
        imp.items.retain(|ii| {
            let Some(a) = ii.alias.as_deref() else {
                return true;
            };
            if !have.contains(&ii.name.as_str())
                || declared.contains(a)
                || twice.iter().any(|t| t == a)
            {
                return true;
            }
            if a != ii.name {
                subst.insert(a.to_string(), alias_target(&ii.name, ii.span));
            }
            false
        });
    }
    if subst.is_empty() {
        return;
    }
    let items = &mut program.items[..user];
    let hidden = crate::import_alias::local_uses(items);
    for item in items {
        crate::import_alias::rewrite_item(item, &subst, &hidden);
    }
}

/// Every generic parameter name `items` declare, on an item or a method.
fn generic_param_names(items: &[Item], out: &mut std::collections::HashSet<String>) {
    let mut add = |g: &Option<crate::ast::GenericParams>| {
        for p in g.iter().flat_map(|g| &g.params) {
            out.insert(p.name.clone());
        }
    };
    for item in items {
        match item {
            Item::Function(f) => add(&f.generic_params),
            Item::StructDef(d) => add(&d.generic_params),
            Item::EnumDef(d) => add(&d.generic_params),
            Item::TraitDef(t) => {
                add(&t.generic_params);
                for ti in &t.items {
                    if let crate::ast::TraitItem::Method(m) = ti {
                        add(&m.generic_params);
                    }
                }
            }
            Item::ImplBlock(b) => {
                add(&b.generic_params);
                for ii in &b.items {
                    if let crate::ast::ImplItem::Method(m) = ii {
                        add(&m.generic_params);
                    }
                }
            }
            Item::TypeAlias(a) => add(&a.generic_params),
            _ => {}
        }
    }
}

/// `name` as the one-segment type path an alias is rewritten to.
fn alias_target(name: &str, span: Span) -> crate::ast::TypeExpr {
    crate::ast::TypeExpr {
        kind: crate::ast::TypeKind::Path(crate::ast::PathExpr {
            segments: vec![name.to_string()],
            generic_args: None,
            effect_args: None,
            span,
        }),
        span,
    }
}

/// Fold every named import of one gated module into its first import:
/// `import std.pool.{Pool};` and `import std.pool.{PoolError};` are one
/// `import std.pool.{Pool, PoolError};`. Each import splices the module
/// items it reaches, so two lines of one module spliced `PoolError`'s
/// `impl Error` twice, a conflicting impl (B-2026-11-16-190).
fn merge_gated_imports(program: &mut Program) {
    let mut first: HashMap<Vec<String>, usize> = HashMap::new();
    let mut moved: Vec<(usize, Vec<crate::ast::ImportItem>)> = Vec::new();
    // Only the imports folded away go, not a plain `import m;`.
    let mut emptied = vec![false; program.items.len()];
    for (i, item) in program.items.iter_mut().enumerate() {
        let Item::Import(imp) = item else { continue };
        if imp.is_wildcard || imp.items.is_empty() || !is_gated_stdlib_module(&imp.path) {
            continue;
        }
        match first.get(&imp.path) {
            Some(&at) => {
                moved.push((at, std::mem::take(&mut imp.items)));
                emptied[i] = true;
            }
            None => {
                first.insert(imp.path.clone(), i);
            }
        }
    }
    if moved.is_empty() {
        return;
    }
    for (at, items) in moved {
        if let Item::Import(imp) = &mut program.items[at] {
            for ii in items {
                if !imp
                    .items
                    .iter()
                    .any(|have| have.name == ii.name && have.alias == ii.alias)
                {
                    imp.items.push(ii);
                }
            }
        }
    }
    let mut i = 0;
    program.items.retain(|_| {
        i += 1;
        !emptied[i - 1]
    });
}

pub fn expand_gated_stdlib_imports(program: &mut Program) {
    // `import std.mem;` names the module whose functions every program
    // already calls as `mem.f(..)` (design.md §15 `mem.zeroed`), so it binds
    // nothing new and is dropped (FF4).
    program.items.retain(|item| !is_std_mem_import(item));
    // `import std.path;` + `path.f(..)` → `import std.path.{f};` + `f(..)`.
    crate::module_binding::expand_single_file_std_module_bindings(program);
    merge_gated_imports(program);
    alias_library_globals(program);
    let mut appended: Vec<Item> = Vec::new();
    // A program's own items and its explicit imports beat a wildcard
    // (design.md § Wildcards).
    let named_here: std::collections::HashSet<String> = program
        .items
        .iter()
        .flat_map(|item| match item {
            Item::Function(f) => vec![f.name.clone()],
            Item::StructDef(s) => vec![s.name.clone()],
            Item::EnumDef(e) => vec![e.name.clone()],
            Item::TraitDef(t) => vec![t.name.clone()],
            Item::Import(imp) if !imp.is_wildcard => imp
                .items
                .iter()
                .map(|ii| ii.alias.clone().unwrap_or_else(|| ii.name.clone()))
                .collect(),
            _ => Vec::new(),
        })
        .collect();
    // The program's own items: a module type the import did not list is
    // renamed when it would meet one of these (B-2026-10-19-10).
    let own_names: std::collections::HashSet<String> = program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Function(f) => Some(f.name.clone()),
            Item::StructDef(s) => Some(s.name.clone()),
            Item::EnumDef(e) => Some(e.name.clone()),
            Item::TraitDef(t) => Some(t.name.clone()),
            _ => None,
        })
        .collect();
    // Which gated traits the imports leave out: once spliced, the imports
    // are gone, and an impl the splice brings along names its trait whether
    // the program imported it or not (B-2026-11-20-115).
    let gated_imports: Vec<&crate::ast::ImportDecl> = program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Import(imp) if is_gated_stdlib_module(&imp.path) => Some(imp),
            _ => None,
        })
        .collect();
    if !gated_imports.is_empty() {
        let mut left_out = Vec::new();
        for (path, module) in GATED_STDLIB_PROGRAMS.iter() {
            for it in &module.items {
                let Item::TraitDef(t) = it else { continue };
                let imported = gated_imports.iter().any(|imp| {
                    imp.path == *path
                        && (imp.is_wildcard || imp.items.iter().any(|ii| ii.name == t.name))
                });
                if !imported && !own_names.contains(&t.name) {
                    left_out.push((t.name.clone(), path.clone()));
                }
            }
        }
        program.unimported_gated_traits = left_out;
    }
    for item in &mut program.items {
        let Item::Import(imp) = item else { continue };
        if let Some((have, _)) = library_global_module(&imp.path) {
            let gated = is_gated_stdlib_module(&imp.path);
            if imp.is_wildcard && !gated {
                imp.items.clear();
                imp.is_wildcard = false;
            } else {
                imp.items
                    .retain(|ii| ii.alias.is_some() || !have.contains(&ii.name.as_str()));
            }
            // A module of globals with Kāra items as well (`std.time`) splices
            // those below.
            if !gated {
                continue;
            }
        }
        // `import std.path.*;` names every public item of the module.
        if imp.is_wildcard {
            if let Some(mut all) = gated_module_public_items(&imp.path, imp.span) {
                all.retain(|ii| !named_here.contains(&ii.name));
                imp.items = all;
                imp.is_wildcard = false;
            }
        }
        let Some(mut expansion) = gated_items_for_import(&imp.path, &imp.items) else {
            continue;
        };
        // The `escaping` keyword lives beside the tree, keyed by the type's
        // span: the module's own set comes with its items, or a spliced
        // `escaping Fn(..)` parameter reads as non-escaping and a closure
        // passed to it is never checked as escaping (B-2026-11-16-196).
        if let Some((_, module)) = GATED_STDLIB_PROGRAMS
            .iter()
            .find(|(p, _)| p.as_slice() == imp.path.as_slice())
        {
            program
                .escaping_fn_types
                .extend(module.escaping_fn_types.iter().cloned());
        }
        privatize_unlisted_types(&mut expansion, &imp.path, &imp.items, &own_names);
        // Drop exactly the import items that expanded; keep the rest.
        let expanded_names: Vec<&str> = expansion
            .iter()
            .map(|it| match it {
                Item::Function(f) => f.name.as_str(),
                Item::StructDef(s) => s.name.as_str(),
                Item::EnumDef(e) => e.name.as_str(),
                Item::TraitDef(t) => t.name.as_str(),
                Item::EffectResource(r) => r.name.as_str(),
                Item::TypeAlias(a) => a.name.as_str(),
                _ => "",
            })
            .collect();
        imp.items.retain(|ii| {
            let bound = ii.alias.as_ref().unwrap_or(&ii.name);
            !expanded_names.contains(&bound.as_str())
        });
        appended.extend(expansion);
    }
    // Imports left with zero items would confuse downstream passes —
    // remove them entirely. A WILDCARD is exempt: it parses with an empty
    // `items` and is filled in later by `module::expand_wildcard_imports`, so
    // dropping it here would delete the declaration before it ever expanded.
    program.items.retain(|item| match item {
        Item::Import(imp) => !imp.items.is_empty() || imp.is_wildcard,
        _ => true,
    });
    // Dedup auto-spliced effect resources by name: a resource can arrive
    // both explicitly (`import std.web.Timer`) and via a producer's
    // referenced-resource auto-splice (`import std.web.time.after`); a
    // second `effect resource Timer;` in the program would be a duplicate
    // definition (`collect_effect_resource` errors). Keep the first.
    let mut seen_resources: std::collections::HashSet<String> = std::collections::HashSet::new();
    appended.retain(|item| match item {
        Item::EffectResource(r) => seen_resources.insert(r.name.clone()),
        _ => true,
    });
    // Flag every spliced item as stdlib-origin, exactly as
    // `synthetic_gated_modules` does for the same items reached by the other
    // path. Without this the splice lands genuinely-stdlib declarations in the
    // user program tree carrying `stdlib_origin = false`, so no downstream
    // pass can tell a stdlib `struct Match` from a user-written one — which is
    // what left codegen's prelude-shadowing guard unable to cover the regex
    // types (B-2026-08-02-13). The flag is the truth about where the item came
    // from, so setting it here is a correctness fix in its own right.
    for item in &mut appended {
        match item {
            Item::Function(f) => f.stdlib_origin = true,
            Item::StructDef(s) => s.stdlib_origin = true,
            Item::EnumDef(e) => e.stdlib_origin = true,
            Item::TraitDef(t) => t.stdlib_origin = true,
            Item::ImplBlock(b) => mark_impl_methods_stdlib(b),
            _ => {}
        }
    }
    program.items.extend(appended);
    dedup_spliced_items(&mut program.items);
    // `std.log`'s level calls with fields become their call chains.
    crate::log_calls::rewrite_log_calls(program);
}

/// A baked-stdlib method's stability annotations: the `#[unstable]` payload
/// and the `#[deprecated]` payload, either or both of which may be present.
/// Value type of [`STDLIB_METHOD_STABILITY`].
pub type StabilityPayload = (Option<Unstable>, Option<Deprecation>);

/// Baked-stdlib method-level `#[unstable]` / `#[deprecated]` payloads,
/// keyed by `"TargetType.method"` (e.g. `"Server.serve_static"`).
///
/// **Why a separate table.** Baked stdlib impls live in [`STDLIB_PROGRAMS`]
/// and are walked by the typechecker directly (`register_baked_stdlib` →
/// `env_add_impl`); they never reach the resolver's `collect_impl` pass, so
/// their method-level stability attributes never land in the symbol table's
/// `unstables` / `deprecations` sidecars the way *user-authored* impl methods
/// do (`record_unstable_if_present` / `record_deprecation_if_present`). And
/// `ImplInfo.methods` (`env.impls`) stores only `FunctionSig`, which drops
/// the attributes. This table is the baked-stdlib mirror of those sidecars:
/// the method-aware use-site lint (`TypeChecker::check_method_stability`)
/// consults the symbol-table sidecar for user methods and *this* table for
/// baked-stdlib methods. Built once, lazily, from the parsed stdlib AST so
/// any future `#[unstable]` / `#[deprecated]` stdlib method tag is picked up
/// with no further wiring.
pub static STDLIB_METHOD_STABILITY: LazyLock<HashMap<String, StabilityPayload>> =
    LazyLock::new(|| {
        let mut out: HashMap<String, StabilityPayload> = HashMap::new();
        for (_, program) in STDLIB_PROGRAMS.iter() {
            for item in &program.items {
                let Item::ImplBlock(imp) = item else { continue };
                // Inherent + trait impls both contribute; the key is the target
                // type's nominal name (last path segment, so `impl[T] Vec[T]`
                // keys under `Vec`). Generic args don't participate in the key.
                let TypeKind::Path(path) = &imp.target_type.kind else {
                    continue;
                };
                let Some(type_name) = path.segments.last() else {
                    continue;
                };
                for impl_item in &imp.items {
                    let crate::ast::ImplItem::Method(method) = impl_item else {
                        continue;
                    };
                    if method.unstable.is_none() && method.deprecation.is_none() {
                        continue;
                    }
                    out.insert(
                        format!("{type_name}.{}", method.name),
                        (method.unstable.clone(), method.deprecation.clone()),
                    );
                }
            }
        }
        out
    });

/// Compiler builtins / I/O functions visible without import. Implementations
/// stay compiler-side (`!` return type, source-location capture, release
/// elision) per `docs/design.md § Module System › Prelude` — only the names
/// live here.
/// Fixed parameter counts for the prelude functions that HAVE one.
///
/// B-2026-08-18-47. `karac fix` auto-applies `did you mean` renames, and the
/// resolver registers every prelude function with an EMPTY `param_names`, so it
/// could not tell `forget` (one parameter) from a zero-parameter user function.
/// An undefined `format("{}", 1)` was therefore rewritten to `forget("{}", 1)`,
/// the memory intrinsic, by a tool nobody reviews.
///
/// Only entries whose arity the typechecker actually FIXES appear here. The
/// variadic and overloaded ones — `print`, `println`, `panic`, `assert`, `dbg`,
/// `with_provider`, … — are deliberately absent, and their absence means "do
/// not gate", never "zero parameters": dropping the auto-fix for a typo of
/// `println` would cost far more than the bad renames it prevents (measured:
/// 6,052 good prelude-name recoveries against a handful of bad ones).
///
/// KEPT HONEST BY `prelude_fn_arity_table_matches_the_typechecker` in
/// tests/resolver.rs, which asks the compiler for each entry rather than
/// trusting this list — a second copy of knowledge the typechecker already has
/// can only be safe if something checks the two agree.
pub const PRELUDE_FN_ARITY: &[(&str, usize)] = &[
    ("size_of", 0),
    ("align_of", 0),
    ("forget", 1),
    ("volatile_read", 1),
    ("volatile_write", 2),
    ("fence", 1),
    ("compiler_fence", 1),
    ("swap", 2),
    ("replace", 2),
    ("take", 1),
    ("drop", 1),
    ("sleep_ms", 1),
    ("__sleep_ns", 1),
    ("spawn", 1),
    ("collect_all_vec", 1),
    ("with_span", 2),
    ("tracing_active_span", 0),
    ("tracing_level_enabled", 1),
    ("tracing_emit_event", 1),
    ("tracing_set_min_level", 1),
    ("tracing_reset", 0),
    ("min", 2),
    ("max", 2),
    ("clamp", 3),
];

/// The declared parameter count for a prelude function, or `None` when it is
/// variadic / overloaded and no single count applies. See [`PRELUDE_FN_ARITY`].
pub fn prelude_fn_arity(name: &str) -> Option<usize> {
    PRELUDE_FN_ARITY
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, a)| *a)
}

pub const PRELUDE_FUNCTIONS: &[&str] = &[
    "todo",
    "unreachable",
    "panic",
    "dbg",
    "print",
    "println",
    "eprint",
    "eprintln",
    "assert",
    "assert_eq",
    "assert_ne",
    // Scoped provider injection — see docs/design.md § Provider-Rooted
    // Resources. The parser accepts it as an ordinary identifier; the
    // interpreter intercepts the `with_provider[R](p, || body)` call shape
    // to push/pop a provider frame (see Interpreter::match_with_provider).
    "with_provider",
    // Compile-time layout introspection intrinsics — see
    // `runtime/stdlib/intrinsics.kara`. The typechecker intercepts every
    // call site (`infer_layout_query_intrinsic`) to validate the type
    // argument and emit `E_OPAQUE_TYPE_NO_KNOWN_SIZE` for opaque foreign
    // types; codegen intercepts (`compile_layout_query_intrinsic`) to
    // emit the LLVM size / ABI-alignment constant. The prelude entry
    // here is what makes the resolver accept the bare identifier — baked
    // stdlib bypasses the resolver per the comment in
    // `register_baked_stdlib`, so the resolver-side registration is
    // additive on top of the typechecker / codegen wiring.
    "size_of",
    "align_of",
    // `forget[T](value)` — consume `value`, suppress its destructor
    // (design.md § Exported C ABI, additive-interop Slice 4; roadmap
    // `std.mem` § `forget`). Declared in `runtime/stdlib/intrinsics.kara`
    // with an owned param so the ownership checker + drop oracle consume
    // it (no scheduled drop); codegen intercepts the call
    // (`compile_call`) to suppress the caller-side cleanup and emit
    // nothing — the value is handed off (leaked from Kāra's view), the
    // FFI ownership-handoff primitive.
    "forget",
    // `ref_eq[T](a: ref T, b: ref T) -> bool` — reference-identity comparison
    // for `shared struct` / `shared enum` handles (design.md § Equality
    // Semantics). Declared `#[compiler_builtin]` in
    // `runtime/stdlib/intrinsics.kara`; the typechecker intercepts the call
    // (`infer_ref_eq_intrinsic`) to require a `shared` argument type, the
    // interpreter compares `Arc` identity, and codegen emits an `icmp eq` on
    // the two heap pointers. Registered here so the bare identifier resolves.
    "ref_eq",
    // `volatile_read[T](src: *const T) -> T with reads(Hardware)` /
    // `volatile_write[T](dst: *mut T, value: T) with writes(Hardware)` —
    // the MMIO intrinsics (`unsafe`), declared `#[compiler_builtin]` in
    // `runtime/stdlib/intrinsics.kara`. Codegen intercepts the call
    // (`compile_call`) and emits a volatile load/store; the interpreter
    // rejects it (no raw-pointer representation); the `unsafe_op` lint
    // requires an `unsafe { }` wrap. Registered here so the bare
    // identifiers resolve.
    "volatile_read",
    "volatile_write",
    // `fence(order)` / `compiler_fence(order)` — standalone atomic memory
    // barriers taking a `MemoryOrdering` literal (`unsafe` / safe respectively),
    // declared `#[compiler_builtin]` in `runtime/stdlib/intrinsics.kara`.
    // Codegen intercepts the call and emits an LLVM `fence` (cross-thread /
    // singlethread syncscope); the interpreter runs the empty bodies as a
    // single-threaded no-op. Registered here so the bare identifiers resolve.
    "fence",
    "compiler_fence",
    // `std.mem` § `swap` / `replace` (roadmap Phase 8) — move-without-drop
    // primitives over `mut ref` places. Declared `#[compiler_builtin]` in
    // `runtime/stdlib/mem.kara`; intercepted at the call site in the
    // interpreter (`eval_call`) and codegen (`compile_call`) — the stub
    // bodies never lower. Registered here so the bare identifiers resolve.
    "swap",
    "replace",
    // `std.mem::take[T: Default](dest: mut ref T) -> T` — move-out-and-reset.
    // Unlike `swap`/`replace` this is a REAL Kāra body (`replace(dest,
    // T.default())`), not a `#[compiler_builtin]`; it monomorphizes per
    // concrete `T`. Registered here so the bare identifier resolves.
    "take",
    // `std.mem::zeroed[T: Pod]() -> T` (design.md §15, FF4): the all-zeros
    // `T`, built by the MIR builder (`mem_call`). Registered here so the
    // bare identifier resolves.
    "zeroed",
    // `std.mem::drop[T](x: own T)` — ends a value's life early; an ordinary
    // body (B-2026-11-09-72). Registered here so the bare identifier resolves.
    "drop",
    // `std.time::sleep_ms(ms: i64) with suspends` — native async sleep,
    // the leaf `suspends` timer primitive (auto-par divergence slice
    // A2a-2.2). See `runtime/stdlib/time.kara`. Codegen intercepts the
    // call (`compile_call`) and emits the park-on-timer state machine;
    // the prelude entry makes the resolver accept the bare identifier.
    "sleep_ms",
    // `sleep_ms` by the nanosecond, which `std.time.sleep` calls.
    "__sleep_ns",
    // Phase 6 line 186 slice 1 — free-fn `spawn[T](f: Fn() -> T) ->
    // TaskHandle[T]`. Counterpart to `TaskGroup.spawn`; uses an
    // ambient process-wide scope rather than a user-controlled
    // `TaskGroup` scope. See `runtime/stdlib/task_group.kara`. The
    // ownership-side walker (`src/ownership/par_helpers.rs`) has
    // recognised bare-identifier `spawn` as a par-region boundary
    // since the Phase 7 codegen entry "OwnershipChecker Phase 2"
    // shipped 2026-05-18 — registering the name here promotes the
    // call from "boundary-detected unknown callee" to a real
    // stdlib item without changing the boundary-detection behavior.
    "spawn",
    // `channel[T](cap: i64) -> (Sender[T], Receiver[T])`
    // (docs/library/concurrency.md § Channels; B-2026-10-15-11). Its body
    // is in `runtime/stdlib/source/sync.kara`, which only the MIR pipeline
    // appends; the checker types every call (`infer_call`), so the name
    // resolves without the library text too.
    "channel",
    // Phase 6 — `collect_all_vec[T, E](fs: Vec[Fn() -> Result[T, E]]) ->
    // Vec[Result[T, E]]`. Gather-all-errors homogeneous parallel
    // primitive (decl in `runtime/stdlib/task_group.kara`). Like
    // `spawn`, registering the name here promotes the bare-identifier
    // call to a real stdlib item; the call site is intercepted in the
    // interpreter (`eval_collect_all_vec`) and codegen rather than
    // running its `#[compiler_builtin]` placeholder body.
    "collect_all_vec",
    // Phase 6 — `collect_all(|| a, || b, …)`: the heterogeneous
    // fixed-arity (2..=8) gather. No stdlib decl (the return tuple shape
    // varies per arity); the typechecker synthesizes the tuple type
    // (`infer_collect_all`) and the interpreter / codegen intercept the
    // call shape. Registering the name here makes the resolver accept the
    // bare identifier.
    "collect_all",
    // Phase 8 line 153 (active-span propagation) — `std.tracing`.
    // `with_span(span, || body)` installs an ambient active span for the
    // body; the interpreter and codegen intercept the call shape (see
    // `Interpreter::match_with_span` / `match_with_span_call`) like
    // `with_provider`. `tracing_active_span()` reads the active span id
    // (0 = none); the `LogEvent` constructors call it to auto-stamp
    // events, and it's intercepted to the per-thread register rather than
    // running its `#[compiler_builtin]` placeholder body. Registering the
    // names here makes the resolver accept the bare identifiers.
    "with_span",
    "tracing_active_span",
    // Phase 8 line 156 (configurable ambient exporter) — the builtins the
    // rewritten `Log.*` / `Log.set_min_level` / `Log.reset` bodies lower
    // through. Codegen intercepts them to the `karac_tracing_*` process-
    // global config; the interpreter backs them with its tracing fields.
    // (`Log.set_exporter` is intercepted at its call site, not as a bare
    // builtin, so it isn't listed here.)
    "tracing_level_enabled",
    "tracing_emit_event",
    "tracing_set_min_level",
    "tracing_reset",
    // `std.cmp` free functions (roadmap Phase 8 § std.cmp) —
    // `min[T: Ord](a, b)` / `max[T: Ord](a, b)` / `clamp[T: Ord](v, lo, hi)`.
    // Unlike the intercepted builtins above, these are ORDINARY generic
    // stdlib free functions with real Kāra bodies in
    // `runtime/stdlib/ordering.kara` — registering the name here makes the
    // resolver accept the bare identifier; the interpreter registers their
    // bodies from `STDLIB_PROGRAMS` (see `Interpreter::register_builtins`)
    // and codegen seeds them into `generic_fns` for on-demand
    // monomorphization (see `seed_stdlib_generic_free_fns`).
    "min",
    "max",
    "clamp",
];

/// Synthetic span used for every stub item the prelude module emits. The
/// resolver / typechecker recognise span (line 0, column 0) as compiler-
/// generated and allow user definitions to shadow it without raising
/// `E0101 DuplicateDefinition`.
fn synthetic_span() -> Span {
    Span {
        line: 0,
        column: 0,
        offset: 0,
        length: 0,
    }
}

/// Build a stub [`Item`] sequence representing the prelude module's
/// publicly-visible surface. The bodies are intentionally empty — the real
/// shape lives in `register_builtin_types` (typechecker) and the resolver's
/// `register_primitives`. These stubs exist purely so cross-module resolution
/// (`module::canonical_origin`, `module::module_exposes_item`,
/// `resolver::module_top_level_names_for_id`) can see `std.prelude` exposing
/// the right names when user code writes `import std.prelude.X;`.
pub fn synthetic_prelude_items() -> Vec<Item> {
    let span = synthetic_span();
    let mut items: Vec<Item> = Vec::new();

    for &name in PRELUDE_TYPES {
        // Slice 3c: prelude type names that have a baked source declaration
        // splice in the real `Item` from `STDLIB_PROGRAMS` (with
        // `stdlib_origin = true` so the slice-3b resolver gate bypass
        // applies even though user-mode resolver sessions walk this
        // module). All other names continue to use the placeholder stub.
        // Slice 4 grows the baked surface one type at a time.
        if let Some(item) = baked_item_for(name) {
            items.push(item);
        } else {
            items.push(stub_struct(name, &span));
        }
    }
    for &name in PRELUDE_TRAITS {
        // Slice 5a extends the same bake-or-stub split to traits.
        if let Some(item) = baked_item_for(name) {
            items.push(item);
        } else {
            items.push(stub_trait(name, &span));
        }
    }
    for &name in PRELUDE_FUNCTIONS {
        items.push(stub_function(name, &span));
    }
    items
    // Note: prelude *variant* names (`Some`, `None`, `Ok`, `Err`, …) are not
    // exposed as top-level items here. They reach user code via the
    // resolver's scope-0 registration (`register_prelude_symbols`) instead —
    // mirroring Rust, where `use std::option::Some;` is not the path users
    // import variants through. Users that need to qualify a variant write
    // `Option.Some(x)` or import the enum and use `Some(x)` unqualified.
}

/// Look up a top-level item by name across every baked stdlib program.
/// Returns a clone with `stdlib_origin = true` flipped on the matching
/// item kind so the resolver's slice-3b gate bypass applies. Slice 3c
/// uses this from `synthetic_prelude_items`; slice 3d wires the same
/// helper into `register_builtin_types` so the typechecker registers
/// from baked source instead of the hardcoded shape.
fn baked_item_for(name: &str) -> Option<Item> {
    for (_, program) in STDLIB_PROGRAMS.iter() {
        for item in &program.items {
            let matches = match item {
                Item::Function(f) => f.name == name,
                Item::StructDef(s) => s.name == name,
                Item::EnumDef(e) => e.name == name,
                Item::TraitDef(t) => t.name == name,
                _ => false,
            };
            if !matches {
                continue;
            }
            let mut cloned = item.clone();
            match &mut cloned {
                Item::Function(f) => f.stdlib_origin = true,
                Item::StructDef(s) => s.stdlib_origin = true,
                Item::EnumDef(e) => e.stdlib_origin = true,
                Item::TraitDef(t) => t.stdlib_origin = true,
                _ => {}
            }
            return Some(cloned);
        }
    }
    None
}

fn stub_struct(name: &str, span: &Span) -> Item {
    Item::StructDef(StructDef {
        span: *span,
        head: *span,
        attributes: Vec::new(),
        doc_comment: None,
        is_pub: true,
        is_private: false,
        is_shared: false,
        is_par: false,
        // Synthetic prelude stub — no real source position for the
        // `struct` keyword. Carries the item's full span as a benign
        // placeholder; fix_diff edit emission only consults this when
        // a `ConcurrentPlainStruct` diagnostic resolves to the matching
        // StructDef, which never happens for prelude stubs (they don't
        // appear in user `par` blocks).
        struct_keyword_span: *span,
        kind_keyword_span: None,
        no_rc: false,
        name: name.to_string(),
        generic_params: stub_generics(name, span),
        where_clause: None,
        fields: Vec::new(),
        invariants: Vec::new(),
        impl_invariants: Vec::new(),
        stdlib_origin: true,
        deprecation: None,
        unstable: None,
        is_non_exhaustive: false,
        lint_overrides: Vec::new(),
    })
}

/// Generic parameter list for the few prelude types whose generic arity is
/// commonly inspected. The stubs do not have to match the *real* generic
/// arity exactly — they exist only so resolver / typechecker queries that
/// read generic parameter count from the typechecker's `register_builtin_types`
/// env entries stay authoritative; the synthetic module shim never
/// participates in type inference.
fn stub_generics(name: &str, span: &Span) -> Option<GenericParams> {
    let params: &[&str] = match name {
        "Option" | "Vec" | "VecDeque" | "Slice" | "Array" | "Vector" | "Set" | "Atomic"
        | "Mutex" | "SortedSet" | "Channel" | "Sender" | "Receiver" | "BufReader" | "BufWriter"
        | "GpuBuffer" | "PriorityQueue" => &["T"],
        "Result" => &["T", "E"],
        "Map" | "Entry" | "SortedMap" => &["K", "V"],
        _ => return None,
    };
    Some(GenericParams {
        span: *span,
        effect_params: Vec::new(),
        params: params
            .iter()
            .map(|p| GenericParam {
                span: *span,
                name: (*p).to_string(),
                bounds: Vec::new(),
                is_const: false,
                const_type: None,
                variance: Variance::Invariant,
                variance_span: None,
                is_variadic_shape: false,
                default: None,
            })
            .collect(),
    })
}

fn stub_trait(name: &str, span: &Span) -> Item {
    Item::TraitDef(TraitDef {
        span: *span,
        attributes: Vec::new(),
        doc_comment: None,
        is_pub: true,
        is_private: false,
        name: name.to_string(),
        generic_params: None,
        supertraits: Vec::new(),
        trait_effects: None,
        where_clause: None,
        items: Vec::new(),
        stdlib_origin: true,
        deprecation: None,
        unstable: None,
        lint_overrides: Vec::new(),
        on_unimplemented: None,
    })
}

fn stub_function(name: &str, span: &Span) -> Item {
    Item::Function(Function {
        span: *span,
        attributes: Vec::new(),
        doc_comment: None,
        is_pub: true,
        is_private: false,
        is_unsafe: false,
        is_comptime: false,
        name: name.to_string(),
        generic_params: None,
        params: Vec::new(),
        self_param: None,
        self_is_frozen: false,
        self_is_own: false,
        self_span: None,
        return_type: None,
        effects: None,
        requires: Vec::new(),
        ensures: Vec::new(),
        where_clause: None,
        body: Block {
            stmts: Vec::new(),
            final_expr: None,
            span: *span,
        },
        stdlib_origin: true,
        deprecation: None,
        unstable: None,
        is_track_caller: false,
        is_gpu: false,
        inline_hint: None,
        is_cold: false,
        lint_overrides: Vec::new(),
        profile_compat: Vec::new(),
        no_effect: Vec::new(),
        abi: None,
    })
}

/// True iff `path` names the synthetic prelude module.
pub fn is_prelude_path(path: &[String]) -> bool {
    path.len() == PRELUDE_PATH_SEGMENTS.len()
        && path
            .iter()
            .zip(PRELUDE_PATH_SEGMENTS.iter())
            .all(|(a, b)| a == b)
}

/// Visibility every synthetic prelude item carries. Kept as a helper so
/// downstream call sites do not have to repeat the literal.
#[allow(dead_code)]
pub fn prelude_visibility() -> Visibility {
    Visibility::Pub
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B-2026-10-15-107: a spliced gated item keeps spans of its own module,
    /// past the program's text, so no diagnostic in it reads as the
    /// program's, however long the program is.
    #[test]
    fn spliced_library_module_items_keep_their_spans() {
        let pad = "// padding\n".repeat(400);
        let src = format!(
            "import std.path.{{is_absolute, join}};\n{pad}fn main() {{ println(join(\"a\", \"b\")); }}\n"
        );
        let mut parsed = crate::parse(&src);
        expand_gated_stdlib_imports(&mut parsed.program);
        let mut spliced = 0;
        for item in &parsed.program.items {
            let mut lo = usize::MAX;
            crate::span_visitor::visit_item_spans(item, &mut |sp| lo = lo.min(sp.offset));
            if let Item::Function(f) = item {
                if f.name == "main" {
                    assert!(lo < src.len());
                    assert_eq!(gated_module_at(lo), None);
                    continue;
                }
            }
            if lo == usize::MAX {
                continue;
            }
            spliced += 1;
            assert!(lo > src.len(), "a spliced item at {lo}");
            let (path, base) = gated_module_at(lo).expect("a gated module's span");
            assert_eq!(path, &["std", "path"]);
            assert!(lo >= base);
        }
        assert!(spliced >= 2, "{spliced} items spliced");
    }
    use crate::ast::{EnumDef, Item, VariantKind};

    /// Find the `EnumDef` for `name` among the items of the parsed stdlib
    /// program at the given index in `STDLIB_PROGRAMS`. Test helper.
    fn find_enum(idx: usize, name: &str) -> &'static EnumDef {
        let (_, program) = &STDLIB_PROGRAMS[idx];
        for item in &program.items {
            if let Item::EnumDef(e) = item {
                if e.name == name {
                    return e;
                }
            }
        }
        panic!(
            "expected enum `{}` in stdlib program at index {}",
            name, idx
        );
    }

    #[test]
    fn stdlib_sources_contains_option_kara() {
        let names: Vec<&str> = STDLIB_SOURCES.iter().map(|(n, _)| *n).collect();
        assert!(
            names.contains(&"option.kara"),
            "STDLIB_SOURCES should contain option.kara, got: {:?}",
            names
        );
    }

    #[test]
    fn stdlib_sources_contains_result_kara() {
        // CR-202 slice 4a: `Result` joins the baked surface.
        let names: Vec<&str> = STDLIB_SOURCES.iter().map(|(n, _)| *n).collect();
        assert!(
            names.contains(&"result.kara"),
            "STDLIB_SOURCES should contain result.kara, got: {:?}",
            names
        );
    }

    #[test]
    fn stdlib_sources_contains_vec_kara() {
        // CR-202 slice 4b: `Vec` joins the baked surface.
        let names: Vec<&str> = STDLIB_SOURCES.iter().map(|(n, _)| *n).collect();
        assert!(
            names.contains(&"vec.kara"),
            "STDLIB_SOURCES should contain vec.kara, got: {:?}",
            names
        );
    }

    #[test]
    fn stdlib_sources_contains_map_kara() {
        // CR-202 slice 6.1a: Map joins the baked surface.
        let names: Vec<&str> = STDLIB_SOURCES.iter().map(|(n, _)| *n).collect();
        assert!(
            names.contains(&"map.kara"),
            "STDLIB_SOURCES should contain map.kara, got: {:?}",
            names
        );
    }

    #[test]
    fn stdlib_sources_contains_partial_eq_kara() {
        // CR-202 slice 5a: first baked trait file.
        let names: Vec<&str> = STDLIB_SOURCES.iter().map(|(n, _)| *n).collect();
        assert!(
            names.contains(&"partial_eq.kara"),
            "STDLIB_SOURCES should contain partial_eq.kara, got: {:?}",
            names
        );
    }

    #[test]
    fn stdlib_sources_contains_eq_kara() {
        // CR-202 slice 5b: `Eq` joins the baked surface with `: PartialEq`.
        let names: Vec<&str> = STDLIB_SOURCES.iter().map(|(n, _)| *n).collect();
        assert!(
            names.contains(&"eq.kara"),
            "STDLIB_SOURCES should contain eq.kara, got: {:?}",
            names
        );
    }

    #[test]
    fn stdlib_sources_contains_partial_ord_kara() {
        // CR-202 slice 5c: `PartialOrd: PartialEq` joins the baked surface.
        let names: Vec<&str> = STDLIB_SOURCES.iter().map(|(n, _)| *n).collect();
        assert!(
            names.contains(&"partial_ord.kara"),
            "STDLIB_SOURCES should contain partial_ord.kara, got: {:?}",
            names
        );
    }

    #[test]
    fn stdlib_sources_contains_ord_kara() {
        // CR-202 slice 5d: `Ord: PartialOrd + Eq` joins the baked surface.
        let names: Vec<&str> = STDLIB_SOURCES.iter().map(|(n, _)| *n).collect();
        assert!(
            names.contains(&"ord.kara"),
            "STDLIB_SOURCES should contain ord.kara, got: {:?}",
            names
        );
    }

    #[test]
    fn stdlib_sources_contains_hash_kara() {
        // CR-202 slice 5e: `Hash` joins the baked surface (without the
        // `Hasher` bound — that lands when Hasher itself is baked).
        let names: Vec<&str> = STDLIB_SOURCES.iter().map(|(n, _)| *n).collect();
        assert!(
            names.contains(&"hash.kara"),
            "STDLIB_SOURCES should contain hash.kara, got: {:?}",
            names
        );
    }

    #[test]
    fn stdlib_sources_contains_display_and_debug_kara() {
        // CR-202 slices 5f/5g: Display moves to baked (replacing the
        // entry in register_stdlib_traits); Debug joins as a new entry.
        let names: Vec<&str> = STDLIB_SOURCES.iter().map(|(n, _)| *n).collect();
        assert!(names.contains(&"display.kara"));
        assert!(names.contains(&"debug.kara"));
    }

    #[test]
    fn stdlib_sources_contains_reduce_elementwise_traits() {
        // S6a (reduce-elementwise-trait-unification spike): the three
        // surface traits join the baked surface, BEFORE tensor.kara /
        // column.kara (whose impl blocks reference Reduce).
        let names: Vec<&str> = STDLIB_SOURCES.iter().map(|(n, _)| *n).collect();
        for f in [
            "reduce.kara",
            "elementwise_map.kara",
            "elementwise_ord.kara",
        ] {
            assert!(
                names.contains(&f),
                "STDLIB_SOURCES should contain {f}, got: {names:?}"
            );
        }
        let reduce_pos = names.iter().position(|n| *n == "reduce.kara").unwrap();
        let tensor_pos = names.iter().position(|n| *n == "tensor.kara").unwrap();
        let column_pos = names.iter().position(|n| *n == "column.kara").unwrap();
        assert!(reduce_pos < tensor_pos && reduce_pos < column_pos);
    }

    #[test]
    fn stdlib_sources_have_nonempty_bodies() {
        for &(name, src) in STDLIB_SOURCES {
            assert!(
                !src.trim().is_empty(),
                "stdlib source `{}` should not be empty",
                name
            );
        }
    }

    #[test]
    fn stdlib_programs_parses_option_cleanly() {
        // Forces evaluation of the LazyLock; would panic with a parse-error
        // message if the bake source is malformed.
        let programs: &Vec<(&'static str, Program)> = &STDLIB_PROGRAMS;
        assert_eq!(
            programs.len(),
            STDLIB_SOURCES.len(),
            "STDLIB_PROGRAMS should have one entry per STDLIB_SOURCES entry"
        );
    }

    #[test]
    fn baked_option_has_some_and_none_variants() {
        let opt = find_enum(0, "Option");
        let variant_names: Vec<&str> = opt.variants.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(
            variant_names,
            vec!["Some", "None"],
            "baked Option should declare exactly Some(T), None"
        );
    }

    #[test]
    fn baked_option_has_one_generic_param_named_t() {
        let opt = find_enum(0, "Option");
        let params = opt
            .generic_params
            .as_ref()
            .expect("baked Option should declare a generic parameter list");
        let names: Vec<&str> = params.params.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["T"]);
    }

    #[test]
    fn baked_option_some_variant_carries_type_param() {
        let opt = find_enum(0, "Option");
        let some = opt
            .variants
            .iter()
            .find(|v| v.name == "Some")
            .expect("Some variant should exist");
        match &some.kind {
            VariantKind::Tuple(types) => {
                assert_eq!(types.len(), 1, "Some(T) should carry exactly one type");
            }
            other => panic!("expected Some to be Tuple-shaped, got {:?}", other),
        }
    }

    #[test]
    fn baked_option_none_variant_is_unit() {
        let opt = find_enum(0, "Option");
        let none = opt
            .variants
            .iter()
            .find(|v| v.name == "None")
            .expect("None variant should exist");
        assert!(
            matches!(none.kind, VariantKind::Unit),
            "None should be a Unit variant, got {:?}",
            none.kind
        );
    }

    // ── Slice 3d verification: synthetic_prelude_items splices baked Option ──

    fn find_prelude_item<'a>(items: &'a [Item], name: &str) -> Option<&'a Item> {
        items.iter().find(|i| match i {
            Item::Function(f) => f.name == name,
            Item::StructDef(s) => s.name == name,
            Item::EnumDef(e) => e.name == name,
            Item::TraitDef(t) => t.name == name,
            _ => false,
        })
    }

    #[test]
    fn synthetic_prelude_items_returns_baked_option_as_enum_def() {
        // Pre-3c the prelude module exposed Option as `Item::StructDef`
        // (a placeholder stub from `stub_struct`). After 3c the splice
        // should be the real `Item::EnumDef` parsed from
        // `runtime/stdlib/option.kara`.
        let items = synthetic_prelude_items();
        let opt = find_prelude_item(&items, "Option").expect("synthetic prelude exposes Option");
        assert!(
            matches!(opt, Item::EnumDef(_)),
            "Option should be spliced as EnumDef (baked), got {:?}",
            opt
        );
    }

    #[test]
    fn synthetic_prelude_items_returns_baked_result_as_enum_def() {
        // CR-202 slice 4a: same splice path, second file. Confirms the
        // multi-file `STDLIB_SOURCES` path resolves Result through
        // `baked_item_for` rather than falling back to the stub.
        let items = synthetic_prelude_items();
        let res = find_prelude_item(&items, "Result").expect("synthetic prelude exposes Result");
        assert!(
            matches!(res, Item::EnumDef(_)),
            "Result should be spliced as EnumDef (baked), got {:?}",
            res
        );
        let Item::EnumDef(e) = res else {
            unreachable!()
        };
        assert!(
            e.span.line > 0,
            "baked Result should carry a real source span"
        );
        assert!(
            e.stdlib_origin,
            "baked Result should be tagged stdlib_origin = true"
        );
    }

    #[test]
    fn synthetic_prelude_items_returns_baked_vec_as_struct_def() {
        // CR-202 slice 4b: Vec joins the baked surface as a struct.
        // Pre-4b Vec was a `stub_struct` with synthetic span; post-4b it
        // is the real `struct Vec[T] { }` from baked source.
        let items = synthetic_prelude_items();
        let v = find_prelude_item(&items, "Vec").expect("synthetic prelude exposes Vec");
        let Item::StructDef(s) = v else {
            panic!("Vec should be spliced as StructDef (baked), got {:?}", v);
        };
        assert!(s.span.line > 0, "baked Vec should carry a real source span");
        assert!(
            s.stdlib_origin,
            "baked Vec should be tagged stdlib_origin = true"
        );
        let params = s
            .generic_params
            .as_ref()
            .expect("baked Vec should declare a generic param list");
        assert_eq!(
            params
                .params
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            vec!["T"],
        );
    }

    #[test]
    fn synthetic_prelude_items_returns_baked_partial_eq_as_trait_def() {
        // CR-202 slice 5a: first baked trait. Pre-5a `PartialEq` did not
        // appear in `PRELUDE_TRAITS` and was therefore not exposed
        // through the synthetic prelude module at all. After 5a it is a
        // real `Item::TraitDef` from `runtime/stdlib/partial_eq.kara`.
        let items = synthetic_prelude_items();
        let pe =
            find_prelude_item(&items, "PartialEq").expect("synthetic prelude exposes PartialEq");
        let Item::TraitDef(t) = pe else {
            panic!(
                "PartialEq should be spliced as TraitDef (baked), got {:?}",
                pe
            );
        };
        assert!(
            t.span.line > 0,
            "baked PartialEq should carry a real source span"
        );
        assert!(
            t.stdlib_origin,
            "baked PartialEq should be tagged stdlib_origin = true"
        );
        // Should declare exactly one method (`eq`), no associated types.
        let method_names: Vec<&str> = t
            .items
            .iter()
            .filter_map(|i| match i {
                crate::ast::TraitItem::Method(m) => Some(m.name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(method_names, vec!["eq"]);
    }

    #[test]
    fn synthetic_prelude_items_returns_baked_eq_with_partial_eq_supertrait() {
        // CR-202 slice 5b: `Eq` is now `Eq: PartialEq` from baked source.
        // Pre-5b the hardcoded `register_stdlib_traits` array registered
        // `Eq` with no supertraits.
        let items = synthetic_prelude_items();
        let eq = find_prelude_item(&items, "Eq").expect("synthetic prelude exposes Eq");
        let Item::TraitDef(t) = eq else {
            panic!("Eq should be spliced as TraitDef (baked), got {:?}", eq);
        };
        assert!(t.span.line > 0, "baked Eq should carry a real source span");
        assert!(
            t.stdlib_origin,
            "baked Eq should be tagged stdlib_origin = true"
        );
        let supertrait_names: Vec<&str> = t
            .supertraits
            .iter()
            .map(|b| b.path.last().map(|s| s.as_str()).unwrap_or(""))
            .collect();
        assert_eq!(
            supertrait_names,
            vec!["PartialEq"],
            "baked Eq should declare `PartialEq` as its sole supertrait"
        );
        let method_count = t
            .items
            .iter()
            .filter(|i| matches!(i, crate::ast::TraitItem::Method(_)))
            .count();
        assert_eq!(method_count, 0, "Eq should declare no methods of its own");
    }

    #[test]
    fn baked_option_has_real_source_span_not_synthetic() {
        // The placeholder stubs use `synthetic_span()` (line 0, column 0,
        // offset 0). The baked source's span is set by the parser based
        // on the actual byte offset of the `enum Option` declaration in
        // `runtime/stdlib/option.kara`, so it has a non-zero line. This
        // is what 3d's diagnostic-span improvement rests on:
        // Option-related diagnostics now point at the real source rather
        // than the synthetic origin.
        let items = synthetic_prelude_items();
        let opt = find_prelude_item(&items, "Option").unwrap();
        let Item::EnumDef(e) = opt else {
            panic!("expected EnumDef");
        };
        assert!(
            e.span.line > 0,
            "baked Option's span should point at the real source (non-zero line), got line={}",
            e.span.line
        );
    }

    #[test]
    fn baked_option_carries_stdlib_origin_tag() {
        // The slice-3b gate bypass relies on `stdlib_origin = true` on
        // baked items. `baked_item_for` flips it after cloning; verify
        // the splice preserves the flag end to end.
        let items = synthetic_prelude_items();
        let opt = find_prelude_item(&items, "Option").unwrap();
        let Item::EnumDef(e) = opt else {
            panic!("expected EnumDef");
        };
        assert!(
            e.stdlib_origin,
            "baked Option should be tagged stdlib_origin = true"
        );
    }

    #[test]
    fn placeholder_stub_for_unbaked_prelude_type_keeps_synthetic_span() {
        // CR-202 contract: only types with a baked source file get the
        // real-source treatment; everything else continues to use
        // `stub_struct` with a synthetic span. This pins the
        // partial-migration property until the remaining types migrate.
        // `Slice` is a stable picker — it's a built-in primitive
        // (`Type::Slice` in `lower_path_type`) that the per-type slice
        // schedule explicitly defers, so its stub status holds across
        // slice-6.1's mechanical migrations.
        let items = synthetic_prelude_items();
        let slice_item = find_prelude_item(&items, "Slice").expect("Slice is still a prelude name");
        match slice_item {
            Item::StructDef(s) => {
                assert_eq!(
                    s.span.line, 0,
                    "non-baked prelude type should still use synthetic span"
                );
                assert!(
                    s.stdlib_origin,
                    "stubs are still tagged stdlib_origin = true \
                     (the synthetic prelude module IS stdlib origin)"
                );
            }
            other => panic!("Slice should still be a stub StructDef, got {:?}", other),
        }
    }

    // ── Slice 6.3: Stats methods migrated to impl-block ─────────────
    //
    // CR-202 slice 6.3 retires `env.functions["Stats.<method>"]` for
    // every Stats method in favour of
    // `impl Stats { #[compiler_builtin] fn ... }` in baked source.
    // This test pins the AST shape; the dispatch round-trip is covered
    // by `tests/typechecker.rs::test_stats_*_ok` and
    // `tests/interpreter.rs::test_stats_*`.

    /// Assert that the baked stdlib file `file_basename` declares an
    /// inherent (no trait_name) impl block on `target_type` whose methods
    /// include each name in `expected` and that every method carries the
    /// `#[compiler_builtin]` attribute. Test helper used to pin slice-6.3
    /// migrations across multiple types.
    fn assert_inherent_impl_compiler_builtin(
        file_basename: &str,
        target_type: &str,
        expected: &[&str],
    ) {
        let program = STDLIB_PROGRAMS
            .iter()
            .find(|(name, _)| *name == file_basename)
            .map(|(_, p)| p)
            .unwrap_or_else(|| panic!("{} should be in STDLIB_PROGRAMS", file_basename));
        let impls: Vec<_> = program
            .items
            .iter()
            .filter_map(|i| match i {
                Item::ImplBlock(b) => Some(b),
                _ => None,
            })
            .collect();
        let imp = impls
            .iter()
            .find(|b| {
                b.trait_name.is_none()
                    && match &b.target_type.kind {
                        crate::ast::TypeKind::Path(p) => {
                            p.segments.last().is_some_and(|s| s == target_type)
                        }
                        _ => false,
                    }
            })
            .unwrap_or_else(|| {
                panic!(
                    "{} should declare an inherent impl block on `{}`",
                    file_basename, target_type
                )
            });
        for name in expected {
            let method = imp
                .items
                .iter()
                .find_map(|item| match item {
                    crate::ast::ImplItem::Method(m) if m.name == *name => Some(m),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    panic!(
                        "`impl {}` in {} should declare method `{}`",
                        target_type, file_basename, name
                    )
                });
            assert!(
                method
                    .attributes
                    .iter()
                    .any(|a| a.is_bare("compiler_builtin")),
                "{}.{} should carry #[compiler_builtin]",
                target_type,
                name
            );
        }
    }

    #[test]
    fn baked_stats_carries_inherent_impl_with_compiler_builtin_methods() {
        assert_inherent_impl_compiler_builtin(
            "stats.kara",
            "Stats",
            &[
                "sum", "prod", "mean", "variance", "stddev", "median", "min", "max",
            ],
        );
    }

    #[test]
    fn baked_regex_carries_inherent_impl_with_compiler_builtin_methods() {
        assert_inherent_impl_compiler_builtin(
            "regex.kara",
            "Regex",
            &["compile", "is_match", "find", "find_all", "replace_all"],
        );
    }

    #[test]
    fn baked_http_carries_inherent_impl_with_compiler_builtin_methods() {
        assert_inherent_impl_compiler_builtin(
            "http.kara",
            "Client",
            &["new", "get", "post", "request"],
        );
        // Phase-8 line 24 — chained-builder configuration + send.
        assert_inherent_impl_compiler_builtin(
            "http.kara",
            "RequestBuilder",
            &["header", "body", "timeout", "send"],
        );
        // Phase-8 line 32 — `text()` / `bytes()` return-type split
        // (text = String view, bytes = `Vec[u8]` raw-byte view).
        assert_inherent_impl_compiler_builtin(
            "http.kara",
            "Response",
            &["status", "body", "bytes", "header", "headers"],
        );
        assert_inherent_impl_compiler_builtin(
            "http.kara",
            "HttpError",
            &["message", "status", "header", "body", "headers"],
        );
        // Slice B (2026-05-09): server surface. `serve` is the Slice B
        // follow-up handler-dispatch entry (codegen + thin stdlib
        // declaration; runtime extern at `runtime/src/lib.rs:1879`).
        assert_inherent_impl_compiler_builtin(
            "http.kara",
            "Server",
            &["serve_static", "serve", "serve_tls"],
        );
        // HTTP handler ABI trampoline (2026-05-09): F3 method surface —
        // `Request.path()` + `Request.method()` + `Request.body()` +
        // `Request.header(name)` round-trip through the runtime externs
        // and copy bytes into a fresh owned String per call (F2 owned-
        // String contract; `header` wraps the result in `Option[String]`).
        // Phase-8 line 13: `headers()` + `query()` add full-map iteration,
        // each returning `Vec[(String, String)]`.
        assert_inherent_impl_compiler_builtin(
            "http.kara",
            "Request",
            &["path", "method", "body", "header", "headers", "query"],
        );
    }

    #[test]
    fn baked_encoding_carries_inherent_impl_with_compiler_builtin_methods() {
        assert_inherent_impl_compiler_builtin(
            "encoding.kara",
            "Base64",
            &["encode", "encode_url_safe", "decode"],
        );
        assert_inherent_impl_compiler_builtin(
            "encoding.kara",
            "Hex",
            &["encode", "encode_upper", "decode"],
        );
        assert_inherent_impl_compiler_builtin("encoding.kara", "Url", &["encode", "decode"]);
    }

    /// B-2026-08-25-22 — `StableHash` is registered as a baked namespace with
    /// its one associated fn.
    ///
    /// The typechecker learns `siphash24`'s signature from THIS source and
    /// nowhere else (there is no hand-written `env.functions` entry), so a
    /// silent drop of the file from `STDLIB_SOURCES` would turn every call
    /// into `undefined name` — which is precisely the state the row was filed
    /// about, restored by omission.
    #[test]
    fn baked_stable_hash_carries_inherent_impl_with_compiler_builtin_methods() {
        assert_inherent_impl_compiler_builtin("stable_hash.kara", "StableHash", &["siphash24"]);
    }

    /// `drop_carries_soundness` audit gate (design.md § Drop >
    /// "Destructors are NOT soundness mechanisms"; phase-8 § Stdlib
    /// lint — `drop_carries_soundness` audit checklist). Every
    /// `impl Drop` in the baked + gated stdlib must (a) target a type
    /// on the audited allowlist below and (b) carry a
    /// `Drop-skip-sound:` line in the comment block directly above the
    /// impl, recording the answer to "if this Drop never runs, what
    /// becomes unsafe?" — which must be "nothing: only resources
    /// leak; no UB, no type-system violation". Adding a `Drop` impl to
    /// a new stdlib type fails this gate until the audit answer is
    /// written at the impl site and the type is appended here. The
    /// stdlib is baked into the compiler binary, so `cargo test` IS
    /// the stdlib build step (mirrors the variance hygiene gate in
    /// `src/typechecker/variance.rs`).
    #[test]
    fn baked_stdlib_drop_impls_are_audited_drop_skip_sound() {
        // Audited 2026-06-07. Per-type answers live in the
        // `Drop-skip-sound:` comment above each impl.
        const AUDITED: &[&str] = &[
            "BoundedChannel",
            "CriticalSectionGuard",
            "HmacSha256",
            "HmacSha384",
            "HmacSha512",
            "Pool",
            "PoolSlot",
            "PooledConnection",
            "RateLimiter",
            "Request",
            "Semaphore",
            "Sha1",
            "Sha256",
            "Sha384",
            "Sha512",
            "TaskGroup",
            "TcpListener",
            "TcpStream",
            "TlsListener",
            "TlsStream",
            "WebSocket",
        ];

        // (a) Parse-level: every stdlib `impl Drop for X` has an
        // audited `X`.
        let mut seen = std::collections::BTreeSet::new();
        let programs: Vec<(String, &crate::ast::Program)> = STDLIB_PROGRAMS
            .iter()
            .map(|(n, p)| (n.to_string(), p))
            .chain(
                GATED_STDLIB_PROGRAMS
                    .iter()
                    .map(|(path, p)| (path.join("."), *p)),
            )
            .collect();
        for (name, program) in &programs {
            for item in &program.items {
                let Item::ImplBlock(imp) = item else { continue };
                let is_drop = imp
                    .trait_name
                    .as_ref()
                    .and_then(|p| p.segments.last())
                    .is_some_and(|s| s == "Drop");
                if !is_drop {
                    continue;
                }
                let target = match &imp.target_type.kind {
                    crate::ast::TypeKind::Path(p) => p.segments.last().cloned().unwrap_or_default(),
                    _ => String::new(),
                };
                assert!(
                    AUDITED.contains(&target.as_str()),
                    "{name}: `impl Drop for {target}` is not on the \
                     drop_carries_soundness audited allowlist — answer \
                     \"if this Drop never runs, what becomes unsafe?\" \
                     (must be \"nothing — only resources leak\"), record \
                     it in a `Drop-skip-sound:` comment directly above \
                     the impl, and append the type to AUDITED",
                );
                seen.insert(target);
            }
        }
        // Non-vacuity + pruning: the allowlist must be exactly the set
        // of Drop impls found — a stale entry means the impl was
        // removed (prune it); an empty `seen` means the parse-level
        // scan broke.
        let expected: std::collections::BTreeSet<String> =
            AUDITED.iter().map(|s| s.to_string()).collect();
        assert_eq!(
            seen, expected,
            "AUDITED allowlist is out of sync with the stdlib's actual \
             `impl Drop` set",
        );

        // (b) Source-level: the contiguous comment block directly
        // above each `impl … Drop for …` contains the marker.
        let sources = STDLIB_SOURCES
            .iter()
            .map(|(n, s)| (n.to_string(), *s))
            .chain(
                GATED_STDLIB_SOURCES
                    .iter()
                    .map(|(path, s)| (path.join("."), *s)),
            );
        for (name, src) in sources {
            let lines: Vec<&str> = src.lines().collect();
            for (i, line) in lines.iter().enumerate() {
                let t = line.trim_start();
                if !(t.starts_with("impl") && t.contains(" Drop for ")) {
                    continue;
                }
                let audited = (0..i)
                    .rev()
                    .map(|j| lines[j].trim_start())
                    .take_while(|c| c.starts_with("//"))
                    .any(|c| c.contains("Drop-skip-sound:"));
                assert!(
                    audited,
                    "{name}:{}: `impl Drop` lacks a `Drop-skip-sound:` \
                     line in the comment block directly above it",
                    i + 1,
                );
            }
        }
    }
}
