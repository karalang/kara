//! Subcommand argument parsing.
//!
//! Houses `parse_args` (the top-level subcommand dispatcher),
//! `parse_<subcmd>_command` per-subcommand helpers, and
//! `parse_profiles_arg` (the build profile flag).

use crate::scaffold::Template;
use std::process;

use super::help::{has_help_flag, print_subcommand_help};
use super::{BindingsMode, Command, OutputMode, QueryKind};

/// The `; did you mean 'x'?` suffix for an unknown closed-set CLI
/// value within did-you-mean distance of a member, empty otherwise.
fn did_you_mean(value: &str, candidates: &[&str]) -> String {
    match crate::edit_distance::suggest_similar(value, candidates) {
        Some(c) => format!("; did you mean '{c}'?"),
        None => String::new(),
    }
}

/// Every user-facing subcommand, for unknown-command and
/// unknown-help-topic suggestions.
const COMMANDS: &[&str] = &[
    "run", "check", "build", "query", "fmt", "debug", "fix", "migrate", "init", "new", "test",
    "repl", "doc", "cache", "clean", "install", "vendor", "update", "resolve", "explain", "lint",
    "catalog", "help", "version",
];

/// The long flags each subcommand accepts, for the unknown-flag
/// did-you-mean. Scoped per subcommand so a suggestion is always a
/// flag that subcommand would take; `--help` and `--emit-timings`
/// are accepted everywhere and added by the helper. Flags recognized
/// only to error (`--legacy`, `new --data`) are not candidates.
/// Suggestion-only:
/// a flag missing here simply gets no suggestion.
const FMT_FLAGS: &[&str] = &["--check", "--write"];
const RUN_FLAGS: &[&str] = &[
    "--example",
    "--interp",
    "--manifest",
    "--no-manifest",
    "--output",
    "--sequential",
    "--timeout",
];
const CHECK_FLAGS: &[&str] = &[
    "--platform",
    "--concurrency-report",
    "--output",
    "--profiles",
    "--simd-report",
    "--target",
    "--targets",
];
const BUILD_FLAGS: &[&str] = &[
    "--bindings",
    "--concurrency-report",
    "--crate-type",
    "--enable-hot-swap",
    "--features",
    "--mir",
    "--monomorphization-budget",
    "--no-proxy",
    "--offline",
    "--out",
    "--output",
    "--release",
    "--simd-report",
    "--target",
    "--target-cpu",
    "--target-features",
    "--wasm-stack-size",
];
const CACHE_INFO_FLAGS: &[&str] = &["--output"];
const CACHE_KEY_FLAGS: &[&str] = &[
    "--compiler-version",
    "--edition",
    "--output",
    "--pkg",
    "--profile",
    "--target-triple",
    "--version",
];
const DOC_FLAGS: &[&str] = &["--out", "--std"];
const CLEAN_FLAGS: &[&str] = &["--global"];
const INSTALL_FLAGS: &[&str] = &[];
const VENDOR_FLAGS: &[&str] = &["--no-proxy"];
const UPDATE_FLAGS: &[&str] = &["--no-proxy", "--output"];
const RESOLVE_FLAGS: &[&str] = &["--no-proxy", "--offline", "--output"];
const RUN_EXAMPLE_FLAGS: &[&str] = &["--example", "--output", "--sequential"];
const TEST_FLAGS: &[&str] = &["--all", "--interp", "--output"];
const REPL_FLAGS: &[&str] = &["--auto-clone", "--interp"];
const INIT_FLAGS: &[&str] = &["--backend", "--bin", "--cli", "--force", "--lib"];
const NEW_FLAGS: &[&str] = &["--backend", "--cli", "--force", "--lib"];
const MIGRATE_FLAGS: &[&str] = &["--apply", "--atomic", "--force", "--no-atomic"];
const FIX_FLAGS: &[&str] = &["--dry-run"];
const DEBUG_FLAGS: &[&str] = &["--output"];
const CATALOG_FLAGS: &[&str] = &[];
const EXPLAIN_FLAGS: &[&str] = &["--class", "--code", "--concept", "--format"];
const QUERY_AFFECTED_FLAGS: &[&str] = &["--direction", "--tests-only", "--tool"];

/// The `; did you mean '--x'?` suffix for an unknown long flag
/// within did-you-mean distance of one the subcommand accepts,
/// empty otherwise.
fn unknown_flag_suffix(flag: &str, accepted: &[&str]) -> String {
    let name = flag.split('=').next().unwrap_or(flag);
    let mut candidates: Vec<&str> = accepted.to_vec();
    candidates.extend(["--help", "--emit-timings"]);
    if !name.starts_with("--") {
        // A long flag typed with one dash (`-output=json`) names the
        // double-dash spelling it almost certainly meant.
        if name.starts_with('-') && name.len() > 2 {
            let doubled = format!("-{name}");
            if candidates.contains(&doubled.as_str()) {
                return format!("; did you mean '{doubled}'?");
            }
        }
        return String::new();
    }
    did_you_mean(name, &candidates)
}

/// Refuse an unknown `--output=` value, naming the likely mode.
fn unknown_output_mode(value: &str) -> ! {
    eprintln!(
        "error: unknown output mode '{value}'{}. Use json or jsonl.",
        did_you_mean(value, &["json", "jsonl"])
    );
    process::exit(1);
}

pub fn parse_args(args: &[String]) -> Command {
    // `--emit-timings=<file>` applies to every command that runs the
    // pipeline, so it is taken out before any command's own parser sees it
    // (design.md §17 rule 1, B-2026-11-05-17).
    // Arguments after `--` are the program's.
    let ours = args.iter().position(|a| a == "--").unwrap_or(args.len());
    if args[..ours].iter().any(|a| a.starts_with("--emit-timings")) {
        let mut rest = Vec::with_capacity(args.len());
        for (i, a) in args.iter().enumerate() {
            match a.strip_prefix("--emit-timings").filter(|_| i < ours) {
                Some(v) => {
                    let path = v.strip_prefix('=').unwrap_or("");
                    if path.is_empty() {
                        eprintln!(
                            "error: `--emit-timings` takes a file: `--emit-timings=timings.json`"
                        );
                        process::exit(1);
                    }
                    if let Err(e) = crate::mir::lower::set_timings_file(path) {
                        eprintln!("error: cannot write the timings file `{path}`: {e}");
                        process::exit(1);
                    }
                }
                None => rest.push(a.clone()),
            }
        }
        return parse_args(&rest);
    }
    if args.len() < 2 {
        return Command::Help;
    }

    let subcmd = args[1].as_str();

    // Top-level help / version short-circuit. `help <command>` prints
    // that subcommand's scoped help; an unknown topic errors with a
    // suggestion instead of silently printing the general help.
    match subcmd {
        "help" => match args.get(2).map(String::as_str) {
            None => return Command::Help,
            Some(topic) if COMMANDS.contains(&topic) => {
                print_subcommand_help(topic);
                process::exit(0);
            }
            Some(topic) => {
                eprintln!(
                    "error: unknown help topic '{topic}'{}",
                    did_you_mean(topic, COMMANDS)
                );
                eprintln!("Run 'karac help' for usage.");
                process::exit(1);
            }
        },
        "--help" | "-h" => return Command::Help,
        "version" | "--version" | "-V" => return Command::Version,
        _ => {}
    }

    // Subcommand-scoped `--help` / `-h`: print help for that subcommand and
    // exit 0 before its arg parser rejects the flag as "unknown".
    if has_help_flag(&args[2..]) {
        print_subcommand_help(subcmd);
        process::exit(0);
    }

    match subcmd {
        "run" => {
            // Check for --example NAME before the generic file-arg parser.
            if args.iter().skip(2).any(|a| a == "--example") {
                parse_run_example_command(args)
            } else {
                parse_run_command(args)
            }
        }
        "check" => parse_check_command(args),
        "build" => parse_build_command(args),
        "query" => parse_query_command(args),
        "fmt" => {
            let (mut paths, mut check, mut write) = (Vec::new(), false, false);
            for arg in &args[2..] {
                match arg.as_str() {
                    "--check" => check = true,
                    "--write" => write = true,
                    a if a.starts_with("--") => {
                        eprintln!(
                            "error: unknown flag '{a}'{} for `karac fmt`",
                            unknown_flag_suffix(a, FMT_FLAGS)
                        );
                        process::exit(1);
                    }
                    // A single-dash spelling of an accepted long flag
                    // (`-check`) is a typo, not a path; other
                    // dash-prefixed names stay paths.
                    a if matches!(a, "-check" | "-write" | "-help") => {
                        eprintln!(
                            "error: unknown flag '{a}'{} for `karac fmt`",
                            unknown_flag_suffix(a, FMT_FLAGS)
                        );
                        process::exit(1);
                    }
                    _ => paths.push(arg.clone()),
                }
            }
            Command::Fmt {
                paths,
                check,
                write,
            }
        }
        "debug" => parse_debug_command(args),
        "fix" => parse_fix_command(args),
        "migrate" => parse_migrate_command(args),
        "init" => parse_init_command(args),
        "new" => parse_new_command(args),
        "test" => parse_test_command(args),
        "repl" => parse_repl_command(args),
        "doc" => parse_doc_command(args),
        "cache" => parse_cache_command(args),
        "clean" => parse_clean_command(args),
        "install" => parse_install_command(args),
        "vendor" => parse_vendor_command(args),
        "update" => parse_update_command(args),
        "resolve" => parse_resolve_command(args),
        "explain" => parse_explain_command(args),
        "lint" => parse_lint_command(args),
        "catalog" => parse_catalog_command(args),
        // Hidden plumbing for `--target-cpu` validation (phase-10;
        // design.md § CPU Baseline Targeting). Prints LLVM's
        // supported-CPU listing for the given v1 target name to stderr
        // and exits — `karac` re-invokes itself with this argv to
        // capture the registry, because LLVM-C exposes no CPU-listing
        // API (the table only surfaces via MCSubtargetInfo's stderr
        // dump on the pseudo-CPU "help"; rustc ships a custom C++ shim
        // for the same reason). Not documented in `karac help` — the
        // user-facing spelling is `karac build --target-cpu=help`.
        "__list-target-cpus" => {
            if let Some(name) = args.get(2) {
                // Best-effort: an unknown name keeps the default
                // (native) target rather than erroring — the child's
                // contract is "print a listing or print nothing".
                let _ = crate::target::set_active_target(name);
            }
            // A cross build's triple, after the name.
            if let Some(triple) = args.get(3) {
                crate::target::set_cross_triple(triple);
            }
            #[cfg(feature = "llvm")]
            crate::backend::driver::print_target_cpu_listing();
            process::exit(0);
        }
        // Hidden plumbing for the corpus runner's `mir-interp` backend
        // (redesign M1): check one file, build its MIR and run it on the MIR
        // interpreter. Exits with the program's code, or 3 with the stage
        // that refused it on stderr.
        "__mir-run" => {
            let Some(path) = args.get(2) else {
                eprintln!("error: __mir-run requires a file argument");
                process::exit(1);
            };
            let src = std::fs::read_to_string(path).unwrap_or_else(|e| {
                eprintln!("error: {path}: {e}");
                process::exit(1);
            });
            crate::mir::interp::set_source_name(path);
            install_manifest_link(path);
            // The MIR interpreter drops a long chain (a 100 000-node list)
            // by recursion, so it runs on a thread with room for that.
            let result = std::thread::Builder::new()
                .stack_size(1 << 30)
                .spawn(move || crate::mir::lower::run_source_streaming(&src))
                .expect("failed to spawn the MIR interpreter thread")
                .join()
                .unwrap_or_else(|p| std::panic::resume_unwind(p));
            match result {
                Ok(r) => {
                    use std::io::Write;
                    print!("{}", r.output);
                    let _ = std::io::stdout().flush();
                    eprint!("{}", r.stderr);
                    match (&r.outcome, r.exit_code()) {
                        (_, Some(code)) => process::exit(code),
                        (crate::mir::interp::Outcome::Error(e), None) => {
                            eprintln!("error[mir]: run: {e}");
                            process::exit(3);
                        }
                        _ => process::exit(3),
                    }
                }
                Err(e) => {
                    eprintln!("error[mir]: {e}");
                    process::exit(3);
                }
            }
        }
        // Hidden plumbing for the corpus runner's `mir-llvm` backend
        // (redesign M2): build one file's MIR, compile it to LLVM IR and run
        // it under `karac_jit_runner`. Exits with the program's code, or 3
        // with the stage that refused it on stderr.
        #[cfg(feature = "llvm")]
        "__mir-llvm-run" => {
            let Some(path) = args.get(2) else {
                eprintln!("error: __mir-llvm-run requires a file argument");
                process::exit(1);
            };
            let src = std::fs::read_to_string(path).unwrap_or_else(|e| {
                eprintln!("error: {path}: {e}");
                process::exit(1);
            });
            crate::mir::interp::set_source_name(path);
            install_manifest_link(path);
            let Some(runner) = crate::backend::runner::locate_karac_jit_runner() else {
                eprintln!("error[mir]: llvm: no karac_jit_runner beside karac");
                process::exit(3);
            };
            let stem = std::env::temp_dir().join(format!("karac-mir-{}", process::id()));
            let code = crate::mir::lower::build_source(&src)
                .map(crate::mir::lower::Lowered::for_this_pool)
                .and_then(|l| {
                    crate::mir::lower::compiled_check(&l)?;
                    crate::backend::mir::compile_mir_for_jit(&l.program, &l.tys, &stem)
                        .map_err(|e| format!("llvm: {e}"))
                });
            let code = code.unwrap_or_else(|e| {
                eprintln!("error[mir]: {e}");
                process::exit(3);
            });
            // The IR, or a split program's objects (B-2026-11-10-5).
            let files = match code {
                crate::backend::mir::JitCode::Ir(ir) => {
                    // `KARAC_MIR_LL=<path>` keeps a copy of the IR for debugging.
                    if let Some(keep) = std::env::var_os("KARAC_MIR_LL") {
                        let _ = std::fs::write(keep, &ir);
                    }
                    let ll = stem.with_extension("ll");
                    if let Err(e) = std::fs::write(&ll, ir) {
                        eprintln!("error[mir]: llvm: {}: {e}", ll.display());
                        process::exit(3);
                    }
                    vec![ll]
                }
                crate::backend::mir::JitCode::Objects(parts) => parts,
            };
            let mut cmd = process::Command::new(runner);
            jit_link_env(&mut cmd);
            program_args_env(&mut cmd);
            let status = cmd.args(&files).status();
            for f in &files {
                let _ = std::fs::remove_file(f);
            }
            match status {
                // A signal death reports `128 + signal`, as `karac run` does,
                // not a bare 101 that reads as a panic (B-2026-11-19-46).
                Ok(s) => process::exit(super::run_check_cmds::exit_code_of(&s)),
                Err(e) => {
                    eprintln!("error[mir]: llvm: karac_jit_runner: {e}");
                    process::exit(3);
                }
            }
        }
        // Hidden plumbing for the corpus runner's `mir-llvm-asan` backend
        // (redesign M2): the same IR as `__mir-llvm-run`, compiled with
        // AddressSanitizer into a native binary linked with `-fsanitize=address`
        // and run. A sanitizer report exits 86 with the report on stderr;
        // otherwise the program's own code, or 3 with the refusing stage.
        // `__mir-llvm-tsan` (M4 item 11) is the same with ThreadSanitizer,
        // linked against the TSan-built runtime archive; `KARAC_THREADS`
        // reaches the program, so it runs on the pool.
        #[cfg(feature = "llvm")]
        cmd @ ("__mir-llvm-asan" | "__mir-llvm-tsan") => {
            let tsan = cmd == "__mir-llvm-tsan";
            let (san, flag, vars): (_, _, &[&str]) = if tsan {
                ("tsan", "-fsanitize=thread", &["TSAN_OPTIONS"])
            } else {
                (
                    "asan",
                    "-fsanitize=address",
                    &["ASAN_OPTIONS", "LSAN_OPTIONS"],
                )
            };
            let Some(path) = args.get(2) else {
                eprintln!("error: {cmd} requires a file argument");
                process::exit(1);
            };
            let src = std::fs::read_to_string(path).unwrap_or_else(|e| {
                eprintln!("error: {path}: {e}");
                process::exit(1);
            });
            crate::mir::interp::set_source_name(path);
            install_manifest_link(path);
            let fail = |e: String| -> ! {
                eprintln!("error[mir]: {e}");
                process::exit(3);
            };
            let ir = crate::mir::lower::build_source(&src)
                .map(crate::mir::lower::Lowered::for_this_pool)
                .and_then(|l| {
                    crate::mir::lower::compiled_check(&l)?;
                    crate::backend::mir::compile_mir_ir(&l.program, &l.tys)
                        .map_err(|e| format!("llvm: {e}"))
                })
                .unwrap_or_else(|e| fail(e));
            let dir = std::env::temp_dir().join(format!("karac-mir-{san}-{}", process::id()));
            if let Err(e) = std::fs::create_dir_all(&dir) {
                fail(format!("{san}: {}: {e}", dir.display()));
            }
            let obj = dir.join("main.o");
            let exe = dir.join("main");
            let compiled = if tsan {
                crate::backend::mir_asan::compile_tsan_object(&ir, &obj)
            } else {
                crate::backend::mir_asan::compile_asan_object(&ir, &obj)
            };
            let built = compiled.and_then(|()| {
                crate::backend::driver::link_executable_with_sanitizer(
                    &obj.to_string_lossy(),
                    &exe.to_string_lossy(),
                    &[flag],
                )
            });
            if let Err(e) = built {
                let _ = std::fs::remove_dir_all(&dir);
                fail(format!("{san}: {e}"));
            }
            let mut cmd = process::Command::new(&exe);
            for var in vars {
                if std::env::var_os(var).is_none() {
                    cmd.env(var, "exitcode=86");
                }
            }
            // LeakSanitizer's exit check can catch ASan's own thread start
            // mid-way: `AsanThread::Init` asks glibc for the new thread's
            // stack, and `pthread_getattr_np`'s cpuset buffer
            // (`__pthread_attr_extension`) is not yet freed when the main
            // thread exits under load. That reads as a 152-byte direct leak
            // with no program frame and does not repeat, so the lane
            // suppresses that one allocation site; a user's LSAN_OPTIONS
            // keeps its own settings and gains the suppression.
            if !tsan {
                let supp = dir.join("lsan.supp");
                if std::fs::write(&supp, "leak:__pthread_attr_extension\n").is_ok() {
                    let own =
                        std::env::var("LSAN_OPTIONS").unwrap_or_else(|_| "exitcode=86".into());
                    cmd.env(
                        "LSAN_OPTIONS",
                        format!("{own}:suppressions={}", supp.display()),
                    );
                }
            }
            program_args_env(&mut cmd);
            let status = cmd.status();
            let _ = std::fs::remove_dir_all(&dir);
            match status {
                Ok(s) => process::exit(super::run_check_cmds::exit_code_of(&s)),
                Err(e) => fail(format!("{san}: {}: {e}", exe.display())),
            }
        }
        // Hidden plumbing for the C10 effect pass (redesign M1): check one
        // file, build and elaborate its MIR, and print every instance's
        // effects as JSON. Exits 3 with the stage that refused it on stderr.
        "__mir-effects" => {
            let Some(path) = args.get(2) else {
                eprintln!("error: __mir-effects requires a file argument");
                process::exit(1);
            };
            let src = std::fs::read_to_string(path).unwrap_or_else(|e| {
                eprintln!("error: {path}: {e}");
                process::exit(1);
            });
            match crate::mir::lower::build_source(&src) {
                Ok(l) => {
                    let report = crate::mir::effects::analyze(&l.program, &l.tys);
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report.to_json()).unwrap()
                    );
                    process::exit(0);
                }
                Err(e) => {
                    eprintln!("error[mir]: {e}");
                    process::exit(3);
                }
            }
        }
        // Bare file path: treat as `karac run <file>`
        other if other.ends_with(".kara") => parse_run_command_from(args, 1),
        other => {
            eprintln!(
                "error: unknown command '{other}'{}",
                did_you_mean(other, COMMANDS)
            );
            eprintln!("Run 'karac help' for usage.");
            process::exit(1);
        }
    }
}

/// Parser for `karac run <file> [flags]`. Tracker line 898 adds
/// `--manifest=<path>` and `--no-manifest` to the run subcommand;
/// the helper preserves the existing `--output=` / `--sequential`
/// / lint flag surface. Called from both the `"run"` arm and the
/// bare-`<file>.kara` arm.
fn parse_run_command(args: &[String]) -> Command {
    parse_run_command_from(args, 2)
}

fn parse_run_command_from(args: &[String], file_idx: usize) -> Command {
    let mut file: Option<String> = None;
    let mut output = OutputMode::Text;
    let mut sequential = false;
    let mut manifest_override: Option<String> = None;
    let mut no_manifest = false;
    let mut lint_overrides = crate::lints::CliLintOverrides::default();
    let mut timeout: Option<std::time::Duration> = None;
    let mut interp = false;
    let mut i = file_idx;
    let mut program_args: Vec<String> = Vec::new();
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            // Everything after `--` belongs to the PROGRAM, not to karac.
            // `karac run prog.kara -- a b c` gives the program argv
            // ["prog.kara", "a", "b", "c"] on every executor (B-2026-07-29-18).
            program_args = args[i + 1..].to_vec();
            break;
        } else if arg == "--output=json" {
            output = OutputMode::Json;
        } else if arg == "--output=jsonl" {
            output = OutputMode::Jsonl;
        } else if arg == "--sequential" {
            sequential = true;
        } else if arg == "--interp" {
            // `--interp`: force the tree-walk interpreter over the default LLJIT
            // executor (Slice 6c JIT-default flip). Ergonomic `KARAC_RUN_JIT=0`.
            interp = true;
        } else if arg == "--legacy" {
            legacy_removed();
        } else if let Some(rest) = arg.strip_prefix("--timeout=") {
            timeout = Some(parse_timeout_arg(rest));
        } else if arg == "--timeout" {
            if i + 1 >= args.len() {
                eprintln!("error: --timeout requires a duration argument");
                process::exit(1);
            }
            timeout = Some(parse_timeout_arg(&args[i + 1]));
            i += 1;
        } else if let Some(rest) = arg.strip_prefix("--manifest=") {
            if rest.trim().is_empty() {
                eprintln!("error: --manifest requires a non-empty path value");
                process::exit(1);
            }
            manifest_override = Some(rest.to_string());
        } else if arg == "--manifest" {
            if i + 1 >= args.len() {
                eprintln!("error: --manifest requires a path argument");
                process::exit(1);
            }
            let val = &args[i + 1];
            if val.trim().is_empty() {
                eprintln!("error: --manifest requires a non-empty path value");
                process::exit(1);
            }
            manifest_override = Some(val.clone());
            i += 1;
        } else if arg == "--no-manifest" {
            no_manifest = true;
        } else if arg.starts_with("--output=") {
            unknown_output_mode(arg.strip_prefix("--output=").unwrap_or(arg));
        } else if try_consume_lint_flag(args, &mut i, &mut lint_overrides) {
            // consumed
        } else if arg.starts_with("--platform=") {
            reject_platform_flag(arg, "run");
        } else if arg.starts_with('-') {
            eprintln!(
                "error: unknown flag '{arg}'{}",
                unknown_flag_suffix(arg, RUN_FLAGS)
            );
            process::exit(1);
        } else if let Some(f) = &file {
            // A second positional is most likely meant for the program, which
            // takes its arguments after `--` (B-2026-10-30-19).
            let rest: Vec<&str> = args[i..]
                .iter()
                .take_while(|a| *a != "--")
                .map(String::as_str)
                .collect();
            eprintln!("error: unexpected argument '{arg}'");
            eprintln!(
                "  help: arguments for the program go after `--`: karac run {f} -- {}",
                rest.join(" ")
            );
            process::exit(1);
        } else {
            file = Some(arg.clone());
        }
        i += 1;
    }
    if manifest_override.is_some() && no_manifest {
        eprintln!("error: --manifest and --no-manifest are mutually exclusive");
        process::exit(1);
    }
    // No file inside a project runs the project's entry, as `karac build`
    // builds it (B-2026-10-30-18).
    let mut library: Option<std::path::PathBuf> = None;
    let file = file.or_else(|| {
        if no_manifest {
            return None;
        }
        let cwd = std::env::current_dir().ok()?;
        let root = crate::manifest::discover_project_root(&cwd)?;
        let entry = crate::walker::bin_entry_path(&root, crate::walker::Platform::host());
        if !entry.is_file() {
            if root.join("src").join("lib.kara").is_file() {
                library = Some(cwd);
            }
            return None;
        }
        let shown = entry.strip_prefix(&cwd).unwrap_or(&entry);
        Some(shown.to_string_lossy().into_owned())
    });
    // A library package (`karac new --lib`) has no `main`, so there is
    // nothing to run; say so rather than suggest the command just typed
    // (B-2026-11-01-14). `karac build` there answers the same way.
    if let (None, Some(cwd)) = (&file, &library) {
        let name = crate::manifest::load_from_cwd(cwd)
            .map(|(_, mf)| mf.name)
            .unwrap_or_default();
        eprintln!("error: library package `{name}` has no src/main.kara to run");
        eprintln!(
            "  help: a library has no `main`: `karac test` runs its tests, and the packages that depend on it run its code"
        );
        process::exit(1);
    }
    let Some(f) = file else {
        eprintln!("error: missing file argument");
        eprintln!(
            "  help: `karac run <file.kara>`, or `karac run` inside a project to run its src/main.kara"
        );
        process::exit(1);
    };
    check_opt_level_env();
    Command::Run {
        file: f,
        output,
        sequential,
        manifest_override,
        no_manifest,
        lint_overrides,
        timeout,
        interp,
        program_args,
    }
}

/// Parse a `--timeout` argument's duration value. Accepts the
/// humantime-style shorthand `Nms` / `Ns` / `Nm` / `Nh` and bare
/// numeric strings (interpreted as seconds for compatibility with
/// shell-typical "--timeout 60"). Rejects negative / zero /
/// unparseable values with a CLI diagnostic + `exit(1)` so a
/// pipeline never silently runs without the cap the operator asked
/// for. Tracker line 861.
fn parse_timeout_arg(raw: &str) -> std::time::Duration {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        eprintln!("error: --timeout requires a non-empty duration value");
        process::exit(1);
    }
    let parsed: Option<std::time::Duration> = if let Some(ms) = trimmed.strip_suffix("ms") {
        ms.trim()
            .parse::<u64>()
            .ok()
            .map(std::time::Duration::from_millis)
    } else if let Some(s) = trimmed.strip_suffix('s') {
        s.trim()
            .parse::<u64>()
            .ok()
            .map(std::time::Duration::from_secs)
    } else if let Some(m) = trimmed.strip_suffix('m') {
        m.trim()
            .parse::<u64>()
            .ok()
            .map(|n| std::time::Duration::from_secs(n * 60))
    } else if let Some(h) = trimmed.strip_suffix('h') {
        h.trim()
            .parse::<u64>()
            .ok()
            .map(|n| std::time::Duration::from_secs(n * 3600))
    } else {
        // Bare integer → seconds, matching the GNU `timeout(1)` default.
        trimmed
            .parse::<u64>()
            .ok()
            .map(std::time::Duration::from_secs)
    };
    match parsed {
        Some(d) if !d.is_zero() => d,
        Some(_) => {
            eprintln!("error: --timeout value '{trimmed}' must be greater than zero");
            process::exit(1);
        }
        None => {
            eprintln!(
                "error: --timeout value '{trimmed}' is not a valid duration \
                 (examples: '60', '500ms', '5m', '1h')"
            );
            process::exit(1);
        }
    }
}

fn parse_check_command(args: &[String]) -> Command {
    let mut file: Option<String> = None;
    let mut output = OutputMode::Text;
    let mut profiles: Option<Vec<crate::manifest::CompileProfile>> = None;
    let mut targets: Option<Vec<String>> = None;
    // `--target=` (singular) vs `--targets=` (plural) — see the project-mode
    // branch at the bottom of this parser.
    let mut target_is_singular = false;
    // The THIRD axis (design.md § Platform-specific modules > Target
    // selection): which `_linux` / `_macos` / `_windows` / `_wasm` files the
    // walk keeps. `None` derives it from the compilation target exactly as
    // before, which is the host for everything but `wasm_*`.
    let mut platforms: Option<Vec<crate::walker::Platform>> = None;
    let mut concurrency_report = false;
    let mut simd_report = false;
    let mut lint_overrides = crate::lints::CliLintOverrides::default();
    let mut i = 2usize;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--output=json" {
            output = OutputMode::Json;
        } else if arg == "--output=jsonl" {
            output = OutputMode::Jsonl;
        } else if let Some(rest) = arg.strip_prefix("--profiles=") {
            profiles = Some(parse_profiles_arg(rest));
        } else if let Some(rest) = arg.strip_prefix("--targets=") {
            targets = Some(parse_targets_arg(rest));
        } else if let Some(rest) = arg.strip_prefix("--target=") {
            // `karac build` spells this SINGULAR, so reaching for
            // `check --target=wasm_browser` is the natural move and used
            // to die on `unknown flag` (B-2026-08-05-29). Accept it as
            // the one-target spelling of `--targets=`; `all` still works
            // through the same parser.
            targets = Some(parse_targets_arg(rest));
            // …but remember WHICH spelling was written. In project mode the
            // plural is a per-file matrix with no meaning yet, while the
            // singular is what `karac build` takes to mean "compile for this
            // target" — and a reader of design.md § Platform-specific modules
            // reaches for `check --target=wasm_wasi` to check the `_wasm`
            // half of a platform split (B-2026-08-20-25).
            target_is_singular = true;
        } else if let Some(rest) = arg.strip_prefix("--platform=") {
            platforms = Some(parse_platforms_arg(rest));
        } else if arg == "--concurrency-report" {
            concurrency_report = true;
        } else if parse_simd_report_flag(arg, &mut simd_report) {
            // consumed `--simd-report` / `--simd-report=verbose`
        } else if arg.starts_with("--output=") {
            unknown_output_mode(arg.strip_prefix("--output=").unwrap_or(arg));
        } else if try_consume_lint_flag(args, &mut i, &mut lint_overrides) {
            // consumed
        } else if arg.starts_with('-') {
            eprintln!(
                "error: unknown flag '{arg}'{}",
                unknown_flag_suffix(arg, CHECK_FLAGS)
            );
            process::exit(1);
        } else if file.is_none() {
            file = Some(arg.clone());
        } else {
            eprintln!("error: unexpected argument '{arg}'");
            process::exit(1);
        }
        i += 1;
    }
    let Some(file) = file else {
        // No file: check the WHOLE package, mirroring bare `karac build`
        // (B-2026-08-20-16). Before this the command answered "missing file
        // argument", so a user told that a single-file check was unreliable on
        // a package member had nowhere to go.
        //
        // `--profiles` and the PLURAL `--targets` are per-file matrices with
        // no project-mode meaning yet; reject them rather than silently
        // ignoring them. The singular `--target=<name>` is a different
        // request — the one `karac build` already honours — so it passes
        // through as the project check's compilation target.
        // `all` is a sweep however it is spelled (`--target=all` too).
        let is_all = targets
            .as_ref()
            .is_some_and(|t| t.iter().any(|n| n == crate::target::ALL_TARGETS_SENTINEL));
        let single_target = match (&targets, target_is_singular) {
            (Some(t), true) if t.len() == 1 && !is_all => Some(t[0].clone()),
            _ => None,
        };
        // `--profiles` is still a per-file matrix. The plural `--targets` is
        // NOT any more: project mode sweeps it the same way it sweeps
        // `--platform`, which is what makes a package's declared
        // `[build].targets` mean something to `karac check`
        // (B-2026-08-20-29 — before this it was silently checked once, under
        // the default target, with the list ignored).
        if profiles.is_some() {
            eprintln!(
                "error: --profiles needs a file argument \
                 (it is a per-file matrix; project-mode support is a follow-up)"
            );
            process::exit(1);
        }
        let target_sweep = match (&targets, target_is_singular) {
            (Some(t), false) => Some(t.clone()),
            (Some(t), true) if is_all => Some(t.clone()),
            _ => None,
        };
        return Command::CheckProject {
            output,
            concurrency_report,
            simd_report,
            lint_overrides,
            target: single_target,
            targets: target_sweep,
            platforms,
        };
    };
    Command::Check {
        file,
        output,
        profiles,
        targets,
        platforms,
        concurrency_report,
        simd_report,
        lint_overrides,
    }
}

/// `--platform=` on a command that EXECUTES or EMITS.
///
/// The flag selects which platform-suffixed files are read. Reading another
/// OS's half is exactly the point on `check`; running or emitting it is not —
/// v1 codegen targets the host triple, so a `--platform=macos` build on Linux
/// would compile macOS-only source into a Linux artifact, and `run` would
/// interpret it on the wrong OS. Name that rather than answering "unknown
/// flag" (B-2026-08-20-29).
fn reject_platform_flag(arg: &str, command: &str) -> ! {
    eprintln!(
        "error: --platform selects which platform-suffixed files are ANALYSED; \
         `karac {command}` targets the host, so another OS's half cannot be \
         {} here. Use `karac check {arg}` to type-check it, and a CI matrix on \
         each host to produce artifacts.",
        if command == "build" {
            "emitted"
        } else {
            "executed"
        }
    );
    process::exit(1);
}

/// Parse the `--platform=` value for `karac check`: one or more of the four
/// OS-suffix platforms, or `all` for the coverage sweep.
///
/// `all` is the point of the flag. design.md's *Missing-platform rule* used to
/// offer `karac check --target all` as "a compile-time guarantee that every
/// target has coverage"; the text was corrected when it turned out no such
/// command existed (B-2026-08-20-25), and this is the command
/// (B-2026-08-20-29).
fn parse_platforms_arg(spec: &str) -> Vec<crate::walker::Platform> {
    use crate::walker::Platform;
    const ALL: &[Platform] = &[
        Platform::Linux,
        Platform::Macos,
        Platform::Windows,
        Platform::Wasm,
    ];
    let spec = spec.trim();
    if spec.is_empty() {
        eprintln!(
            "error: --platform requires at least one platform name \
             (e.g. --platform=all or --platform=linux,macos)"
        );
        process::exit(1);
    }
    if spec == "all" {
        return ALL.to_vec();
    }
    let mut out: Vec<Platform> = Vec::new();
    for name in spec.split(',') {
        let name = name.trim();
        let Some(p) = Platform::from_suffix(name) else {
            eprintln!(
                "error: unknown platform '{name}'{}. Known platforms: linux, macos, \
                 windows, wasm (or `all`).",
                did_you_mean(name, &["linux", "macos", "windows", "wasm", "all"])
            );
            process::exit(1);
        };
        if out.contains(&p) {
            eprintln!("error: duplicate platform '{name}' in --platform");
            process::exit(1);
        }
        out.push(p);
    }
    out
}

/// Parse the `--targets=` value for `karac check` (phase-10
/// multi-target verification). Mirrors `parse_profiles_arg`: a comma-
/// separated list drawn from the closed v1 target set, with `all`
/// expanding to the whole set. Unknown names, duplicates, and empty
/// entries are hard errors — same posture as the manifest-side
/// `[build].targets` parse, and for the same reason (a typo must not
/// silently shrink a CI verification matrix).
fn parse_targets_arg(spec: &str) -> Vec<String> {
    if spec.is_empty() {
        eprintln!(
            "error: --targets requires at least one target name (e.g. --targets=all or --targets=native,wasm_wasi)"
        );
        process::exit(1);
    }
    if spec == "all" {
        return vec![crate::target::ALL_TARGETS_SENTINEL.to_string()];
    }
    let mut out: Vec<String> = Vec::new();
    for raw in spec.split(',') {
        let name = raw.trim();
        if name.is_empty() {
            eprintln!("error: --targets entry must not be empty (got '{spec}')");
            process::exit(1);
        }
        // A target nobody can build is not checked green either: design.md
        // § 16 closes v1 at `native` and `wasm_wasi`, as `[build].targets`
        // and `karac build` do (B-2026-11-15-54).
        if let Some(track) = crate::target::later_track(name) {
            eprintln!(
                "error: target '{name}' is not in v1 ({track}; design.md § 16). Valid targets: \
                 {}, all.",
                crate::target::ALL_CHECK_TARGETS.join(", "),
            );
            process::exit(1);
        }
        if !crate::target::is_v1_target_name(name) {
            let mut candidates: Vec<&str> = crate::target::ALL_CHECK_TARGETS.to_vec();
            candidates.push("all");
            eprintln!(
                "error: unknown target '{}'{}. Valid targets: {}, all.",
                name,
                did_you_mean(name, &candidates),
                crate::target::ALL_CHECK_TARGETS.join(", "),
            );
            process::exit(1);
        }
        if out.iter().any(|t| t == name) {
            eprintln!("error: duplicate target '{name}' in --targets");
            process::exit(1);
        }
        out.push(name.to_string());
    }
    out
}

/// Parse the `--simd-report` / `--simd-report=verbose` flag (slice 5b). The
/// documented spelling is `--simd-report=verbose`; bare `--simd-report` is
/// accepted as an alias (v1 has only the verbose level). Any other value is
/// a hard error so a typo can't silently disable the report. Returns `true`
/// when the arg was a SIMD-report flag (consumed), `false` otherwise.
fn parse_simd_report_flag(arg: &str, simd_report: &mut bool) -> bool {
    if arg == "--simd-report" {
        *simd_report = true;
        true
    } else if let Some(level) = arg.strip_prefix("--simd-report=") {
        if level == "verbose" {
            *simd_report = true;
        } else {
            eprintln!(
                "error: unknown --simd-report level '{level}'{}. Use verbose.",
                did_you_mean(level, &["verbose"])
            );
            process::exit(1);
        }
        true
    } else {
        false
    }
}

/// Parser for `karac build [<file>] [--output=...] [--concurrency-report]`.
/// Mirrors `parse_check_command`'s shape so future build-only flags slot in
/// next to `--concurrency-report` without churning the bare-`build` /
/// project-mode-`build` distinction below.
fn parse_build_command(args: &[String]) -> Command {
    let mut file: Option<String> = None;
    let mut output = OutputMode::Text;
    let mut concurrency_report = false;
    let mut simd_report = false;
    let mut offline = false;
    let mut enable_hot_swap = false;
    let mut no_proxy = false;
    let mut target: Option<String> = None;
    let mut bindings: Option<BindingsMode> = None;
    let mut target_cpu: Option<String> = None;
    let mut target_features: Option<String> = None;
    let mut wasm_threads = false;
    let mut monomorphization_budget = crate::monomorphization::MonomorphizationBudget::default();
    let mut release = false;
    let mut crate_type = crate::cli::NativeCrateType::Bin;
    let mut out_path: Option<String> = None;
    let mut lint_overrides = crate::lints::CliLintOverrides::default();
    let mut i = 2usize;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--output=json" {
            output = OutputMode::Json;
        } else if arg == "--output=jsonl" {
            output = OutputMode::Jsonl;
        } else if arg == "--concurrency-report" {
            concurrency_report = true;
        } else if parse_simd_report_flag(arg, &mut simd_report) {
            // consumed `--simd-report` / `--simd-report=verbose`
        } else if arg == "--offline" {
            offline = true;
        } else if arg == "--enable-hot-swap" {
            enable_hot_swap = true;
        } else if arg == "--no-proxy" {
            no_proxy = true;
        } else if arg == "--release" {
            // Strip debug-only runtime checks (contracts today) from the
            // emitted binary, in both single-file and project mode. See
            // `Command::Build.release` / `Command::BuildProject.release`.
            release = true;
        } else if let Some(level) = arg.strip_prefix("-O") {
            // `-O0` to `-O3` (design.md § `karac build`, review-thread ruling
            // 2026-11-16): the level `KARAC_OPT_LEVEL` sets, which the flag
            // overrides.
            if !matches!(level, "0" | "1" | "2" | "3") {
                eprintln!(
                    "error: unknown optimization level '{arg}': use -O0, -O1, -O2 (the default) or -O3"
                );
                process::exit(1);
            }
            std::env::set_var("KARAC_OPT_LEVEL", level);
        } else if let Some(rest) = arg.strip_prefix("--wasm-stack-size=") {
            // The wasm link's linear-memory shadow stack, in bytes (default
            // 8 MiB; design.md § Targets, B-2026-11-19-44). Validated here so
            // a bad value is an error on any target, then handed to the link
            // as `-O<n>` hands `KARAC_OPT_LEVEL`.
            match crate::target::parse_wasm_stack_size(rest) {
                Ok(n) => std::env::set_var(crate::target::WASM_STACK_SIZE_ENV, n.to_string()),
                Err(e) => {
                    eprintln!("error: {e}");
                    process::exit(1);
                }
            }
        } else if arg == "--mir" {
            // The redesign's pipeline, which is now the default: kept so a
            // script that asks for it explicitly still works.
        } else if arg == "--legacy" {
            legacy_removed();
        } else if let Some(rest) = arg.strip_prefix("--target=") {
            // `--target=<triple>` selects the active target for
            // `[target.<triple>.*]` overlay merge (tracker line 882).
            // Empty value is rejected up front so a typo can't silently
            // disable the overlay.
            if rest.trim().is_empty() {
                eprintln!("error: --target requires a non-empty target triple");
                process::exit(1);
            }
            target = Some(crate::target::target_name_of(rest).to_string());
        } else if arg == "--target" {
            // Space-separated form: `--target <triple>`. Mirrors how
            // operators write the flag in shell scripts that prefer
            // POSIX-style separation.
            if i + 1 >= args.len() {
                eprintln!("error: --target requires a target triple value");
                process::exit(1);
            }
            let val = &args[i + 1];
            if val.trim().is_empty() {
                eprintln!("error: --target requires a non-empty target triple");
                process::exit(1);
            }
            target = Some(crate::target::target_name_of(val).to_string());
            i += 1;
        } else if let Some(rest) = arg.strip_prefix("--target-cpu=") {
            // `--target-cpu=<name|help>` — CPU baseline override
            // (phase-10; design.md § CPU Baseline Targeting). The value
            // space is LLVM's per-target CPU registry, so validation
            // happens in `cmd_build` once the active target is known;
            // only emptiness is a parse-level error.
            if rest.trim().is_empty() {
                eprintln!(
                    "error: --target-cpu requires a non-empty CPU name (or `help` to list them)"
                );
                process::exit(1);
            }
            target_cpu = Some(rest.trim().to_string());
        } else if arg == "--target-cpu" {
            // Space-separated form, mirroring `--target <triple>`.
            if i + 1 >= args.len() || args[i + 1].trim().is_empty() {
                eprintln!("error: --target-cpu requires a CPU name value (or `help` to list them)");
                process::exit(1);
            }
            target_cpu = Some(args[i + 1].trim().to_string());
            i += 1;
        } else if let Some(rest) = arg.strip_prefix("--target-features=") {
            // `--target-features=<+feat,-feat,…|help>` — feature-string
            // override, the `--target-cpu` sibling (design.md § CPU
            // Baseline Targeting > Feature-string override). Token
            // shape and registry membership are validated in
            // `cmd_build` once the active target is known; only
            // emptiness is a parse-level error.
            if rest.trim().is_empty() {
                eprintln!(
                    "error: --target-features requires a non-empty feature list \
                     (e.g. +aes,-sve — or `help` to list them)"
                );
                process::exit(1);
            }
            target_features = Some(rest.trim().to_string());
        } else if arg == "--target-features" {
            // Space-separated form, mirroring `--target-cpu <name>`.
            if i + 1 >= args.len() || args[i + 1].trim().is_empty() {
                eprintln!(
                    "error: --target-features requires a feature list value \
                     (e.g. +aes,-sve — or `help` to list them)"
                );
                process::exit(1);
            }
            target_features = Some(args[i + 1].trim().to_string());
            i += 1;
        } else if let Some(rest) = arg.strip_prefix("--features=") {
            // `--features=<list|help>` — build-feature opt-ins (phase-10;
            // design.md § WASM Concurrency Lowering). Closed set, validated
            // at the parse layer so a typo is an error with the valid set
            // listed. Distinct from `--target-features` (LLVM feature
            // strings): this namespace selects karac-level build shapes.
            wasm_threads = parse_features_value(rest);
        } else if arg == "--features" {
            // Space-separated form, mirroring `--target <triple>`.
            if i + 1 >= args.len() {
                eprintln!(
                    "error: --features requires a value. Use wasm-threads (or `help` to list them)."
                );
                process::exit(1);
            }
            wasm_threads = parse_features_value(&args[i + 1]);
            i += 1;
        } else if let Some(rest) = arg.strip_prefix("--bindings=") {
            // `--bindings=browser|component|none` — WASM output-shape
            // selector (phase-10; design.md § Target Build Artifacts).
            // Validated here at the parse layer so an unknown value is
            // an error with the valid set listed, regardless of target.
            bindings = Some(parse_bindings_value(rest));
        } else if arg == "--bindings" {
            // Space-separated form, mirroring `--target <triple>` (the
            // design.md examples write `--bindings browser`).
            if i + 1 >= args.len() {
                eprintln!("error: --bindings requires a value. Use browser, component, or none.");
                process::exit(1);
            }
            bindings = Some(parse_bindings_value(&args[i + 1]));
            i += 1;
        } else if let Some(rest) = arg.strip_prefix("--crate-type=") {
            // `--crate-type=bin|staticlib|cdylib` — native artifact kind
            // (additive-interop Slice 2; design.md § Exported C ABI).
            crate_type = parse_crate_type_value(rest);
        } else if arg == "--crate-type" {
            // Space-separated form, mirroring `--target <triple>`.
            if i + 1 >= args.len() {
                eprintln!("error: --crate-type requires a value. Use bin, staticlib, or cdylib.");
                process::exit(1);
            }
            crate_type = parse_crate_type_value(&args[i + 1]);
            i += 1;
        } else if arg == "-o" || arg == "--out" {
            // Spaced form `-o <path>` / `--out <path>` (mirrors `cc -o`).
            if i + 1 >= args.len() || args[i + 1].trim().is_empty() {
                eprintln!("error: {arg} requires an output path value");
                process::exit(1);
            }
            out_path = Some(args[i + 1].clone());
            i += 1;
        } else if let Some(rest) = arg.strip_prefix("--out=") {
            if rest.trim().is_empty() {
                eprintln!("error: --out requires a non-empty output path");
                process::exit(1);
            }
            out_path = Some(rest.to_string());
        } else if let Some(rest) = arg.strip_prefix("--monomorphization-budget=") {
            // `--monomorphization-budget=warn:N,error:M` (single-file only,
            // v1.x). Reads the same instantiation table as `karac query
            // monomorphization`; the build enforces the ceilings after
            // typecheck, before codegen. Default thresholds are deferred
            // (phase-7-codegen.md line 266) — the flag is opt-in.
            monomorphization_budget = parse_monomorphization_budget(rest);
        } else if arg.starts_with("--output=") {
            unknown_output_mode(arg.strip_prefix("--output=").unwrap_or(arg));
        } else if try_consume_lint_flag(args, &mut i, &mut lint_overrides) {
            // consumed
        } else if arg.starts_with("--platform=") {
            reject_platform_flag(arg, "build");
        } else if arg.starts_with('-') {
            eprintln!(
                "error: unknown flag '{arg}'{}",
                unknown_flag_suffix(arg, BUILD_FLAGS)
            );
            process::exit(1);
        } else if file.is_none() {
            file = Some(arg.clone());
        } else {
            eprintln!("error: unexpected argument '{arg}'");
            process::exit(1);
        }
        i += 1;
    }
    check_opt_level_env();
    match file {
        Some(f) => Command::Build {
            file: f,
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
        },
        None => {
            // Project-mode monomorphization budget would need the merged
            // multi-module instantiation table; the v1.x mechanism is
            // single-file only. Reject loudly rather than silently drop a
            // budget the user expected to be enforced.
            if monomorphization_budget.is_enabled() {
                eprintln!(
                    "error: --monomorphization-budget is not supported in a package build in 0.8; point it at a single file"
                );
                process::exit(1);
            }
            // Library-artifact producer mode in project builds (additive-
            // interop Slice 2, project-mode `[lib]`): `--crate-type` forwards
            // and overrides the manifest `[lib] crate-type`; `-o` names the
            // artifact (default: `dist/lib<name>.<ext>`). `--release` strips
            // contracts (threaded to `run_multi_file_codegen`); `bindings`
            // threads to the WASM build. All accepted-but-inert as noted.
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
            }
        }
    }
}

/// `KARAC_OPT_LEVEL` names a level `-O` takes, 0 to 3, or nothing; any
/// other value is an error rather than a silent `-O2` (review-thread ruling
/// 2026-11-16).
pub(super) fn check_opt_level_env() {
    if let Ok(v) = std::env::var("KARAC_OPT_LEVEL") {
        if !matches!(v.as_str(), "0" | "1" | "2" | "3") {
            eprintln!("error: KARAC_OPT_LEVEL={v}: expected 0, 1, 2 or 3 (the levels -O0 to -O3)");
            process::exit(1);
        }
    }
}

/// Parse a `--crate-type` value (additive-interop Slice 2; design.md §
/// Exported C ABI). Closed set — `bin` (default, executable),
/// `staticlib` (`.a`), `cdylib` (`.so`/`.dylib`). `lib` / `rlib` /
/// `dylib` (Rust's Kāra-less crate kinds) are intentionally absent — the
/// only library shapes with a stable cross-language contract are the C
/// ones. An unknown value is a hard error listing the set; `help` prints
/// it and exits 0 (static set — resolves at parse time).
fn parse_crate_type_value(value: &str) -> crate::cli::NativeCrateType {
    use crate::cli::NativeCrateType;
    match value.trim() {
        "bin" => NativeCrateType::Bin,
        "staticlib" => NativeCrateType::StaticLib,
        "cdylib" => NativeCrateType::CDylib,
        "help" => {
            println!("Available --crate-type values:");
            println!("  bin         executable (default)");
            println!("  staticlib   C-ABI static library (.a) + emitted C header");
            println!("  cdylib      C-ABI shared library (.so/.dylib) + emitted C header");
            process::exit(0);
        }
        other => {
            eprintln!(
                "error: unknown --crate-type value '{other}'{}. Use bin, staticlib, or cdylib (or `help` to list them).",
                did_you_mean(other, &["bin", "staticlib", "cdylib", "help"])
            );
            process::exit(1);
        }
    }
}

/// Parse a `--features` value (phase-10 build-feature opt-ins). The set
/// is closed at one — `wasm-threads` (design.md § WASM Concurrency
/// Lowering: Web Worker pool + SharedArrayBuffer + atomics on
/// `wasm_browser`) — and an unknown value is a hard error listing it,
/// so a typo can't silently produce a sequential-only build the user
/// thought was threaded. `help` prints the set and exits 0 (the set is
/// static — no LLVM needed, so it resolves at parse time, unlike
/// `--target-cpu=help`). Returns the `wasm_threads` flag; a future
/// second feature widens this to a struct.
fn parse_features_value(value: &str) -> bool {
    match value.trim() {
        "wasm-threads" => true,
        "help" => {
            println!("Available --features values:");
            println!(
                "  wasm-threads    shared-memory multithreading on wasm_browser \
                 (Web Worker pool + SharedArrayBuffer + atomics; deploy with \
                 COOP/COEP headers)"
            );
            process::exit(0);
        }
        other => {
            eprintln!(
                "error: unknown --features value '{other}'{}. Use wasm-threads (or `help` to list them).",
                did_you_mean(other, &["wasm-threads", "help"])
            );
            process::exit(1);
        }
    }
}

/// Parse a `--bindings` value (phase-10 WASM output-shape selector;
/// `design.md § Target Build Artifacts`). The set is closed at three —
/// `browser` | `component` | `none` — and an unknown value is a hard
/// error listing it, so a typo can't silently fall back to the
/// target-inferred default. (`component-paired`, the pre-embedded-WIT
/// paired shape, was removed pre-first-release per the one-release
/// deprecation contract — no release ever carried the spelling.)
fn parse_bindings_value(value: &str) -> BindingsMode {
    match value.trim() {
        "browser" => BindingsMode::Browser,
        "component" => BindingsMode::Component,
        "none" => BindingsMode::None,
        other => {
            eprintln!(
                "error: unknown --bindings value '{other}'{}. Use browser, component, or none.",
                did_you_mean(other, &["browser", "component", "none"])
            );
            process::exit(1);
        }
    }
}

/// Parse `--monomorphization-budget=warn:N,error:M`. Both keys are
/// optional but at least one is required; thresholds must be positive
/// integers and `warn` must not exceed `error`. Any malformed input
/// exits with a diagnostic rather than silently disabling the budget.
fn parse_monomorphization_budget(spec: &str) -> crate::monomorphization::MonomorphizationBudget {
    let mut budget = crate::monomorphization::MonomorphizationBudget::default();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((key, val)) = part.split_once(':') else {
            eprintln!(
                "error: --monomorphization-budget expects warn:N and/or error:M, got '{part}'"
            );
            process::exit(1);
        };
        let n = match val.trim().parse::<usize>() {
            Ok(n) if n >= 1 => n,
            _ => {
                eprintln!(
                    "error: --monomorphization-budget threshold must be a positive integer, got '{}'",
                    val.trim()
                );
                process::exit(1);
            }
        };
        match key.trim() {
            "warn" => budget.warn = Some(n),
            "error" => budget.error = Some(n),
            other => {
                eprintln!(
                    "error: --monomorphization-budget unknown key '{other}'{} (expected 'warn' or 'error')",
                    did_you_mean(other, &["warn", "error"])
                );
                process::exit(1);
            }
        }
    }
    if !budget.is_enabled() {
        eprintln!("error: --monomorphization-budget requires at least one of warn:N or error:M");
        process::exit(1);
    }
    if let (Some(w), Some(e)) = (budget.warn, budget.error) {
        if w > e {
            eprintln!(
                "error: --monomorphization-budget warn:{w} exceeds error:{e}; warn must be <= error"
            );
            process::exit(1);
        }
    }
    budget
}

fn parse_cache_command(args: &[String]) -> Command {
    // `karac cache <info|key> [flags]`. The sub-mode is the first
    // positional after `cache`; absent → error with the supported set
    // listed.
    let sub = match args.get(2).map(|s| s.as_str()) {
        Some("info") => parse_cache_info_args(&args[3..]),
        Some("key") => parse_cache_key_args(&args[3..]),
        Some(other) => {
            eprintln!(
                "error: unknown `karac cache` sub-mode '{other}'{} (expected one of: info, key)",
                did_you_mean(other, &["info", "key"])
            );
            process::exit(1);
        }
        None => {
            eprintln!("error: `karac cache` requires a sub-mode (one of: info, key)");
            process::exit(1);
        }
    };
    let output = scan_output_mode_flag(args);
    Command::Cache { sub, output }
}

fn parse_cache_info_args(rest: &[String]) -> super::CacheSub {
    // `karac cache info` takes no positionals and no flags other than
    // the shared `--output=` recognized at the outer level. Reject
    // anything else with the canonical pattern.
    for arg in rest {
        match arg.as_str() {
            s if s.starts_with("--output=") => {}
            flag if flag.starts_with("--") => {
                eprintln!(
                    "error: unknown flag '{flag}'{} for `karac cache info`",
                    unknown_flag_suffix(flag, CACHE_INFO_FLAGS)
                );
                process::exit(1);
            }
            other => {
                eprintln!(
                    "error: `karac cache info` takes no positional arguments (got '{other}')"
                );
                process::exit(1);
            }
        }
    }
    super::CacheSub::Info
}

fn parse_cache_key_args(rest: &[String]) -> super::CacheSub {
    // `karac cache key --pkg NAME --version V [--edition E] [--profile P]
    // [--target-triple T] [--compiler-version C]`. `--pkg` and
    // `--version` are required; everything else falls back to the
    // active toolchain's defaults at handler time.
    let mut pkg: Option<String> = None;
    let mut version: Option<String> = None;
    let mut edition: Option<String> = None;
    let mut profile: Option<String> = None;
    let mut target_triple: Option<String> = None;
    let mut compiler_version: Option<String> = None;
    // `--pkg NAME` as well as `--pkg=NAME`, as the help's USAGE line spells
    // it (B-2026-11-16-287).
    let joined: Vec<String> = {
        let valued = [
            "--pkg",
            "--version",
            "--edition",
            "--profile",
            "--target-triple",
            "--compiler-version",
        ];
        let mut out = Vec::with_capacity(rest.len());
        let mut it = rest.iter().peekable();
        while let Some(a) = it.next() {
            match it.peek() {
                Some(v) if valued.contains(&a.as_str()) && !v.starts_with("--") => {
                    out.push(format!("{a}={v}"));
                    it.next();
                }
                _ => out.push(a.clone()),
            }
        }
        out
    };
    for arg in &joined {
        let s = arg.as_str();
        if let Some(v) = s.strip_prefix("--pkg=") {
            pkg = Some(v.to_string());
        } else if let Some(v) = s.strip_prefix("--version=") {
            version = Some(v.to_string());
        } else if let Some(v) = s.strip_prefix("--edition=") {
            edition = Some(v.to_string());
        } else if let Some(v) = s.strip_prefix("--profile=") {
            profile = Some(v.to_string());
        } else if let Some(v) = s.strip_prefix("--target-triple=") {
            target_triple = Some(v.to_string());
        } else if let Some(v) = s.strip_prefix("--compiler-version=") {
            compiler_version = Some(v.to_string());
        } else if s.starts_with("--output=") {
            // handled at outer level
        } else if s.starts_with("--") {
            eprintln!(
                "error: unknown flag '{s}'{} for `karac cache key`",
                unknown_flag_suffix(s, CACHE_KEY_FLAGS)
            );
            process::exit(1);
        } else {
            eprintln!("error: `karac cache key` takes no positional arguments (got '{s}')");
            process::exit(1);
        }
    }
    let Some(pkg) = pkg else {
        eprintln!("error: `karac cache key` requires --pkg=NAME");
        process::exit(1);
    };
    let Some(version) = version else {
        eprintln!("error: `karac cache key` requires --version=V");
        process::exit(1);
    };
    super::CacheSub::Key {
        pkg,
        version,
        edition,
        profile,
        target_triple,
        compiler_version,
    }
}

// Scan args for `--output=json|jsonl` regardless of position. Used by
// `parse_cache_command` so the flag can sit either before or after
// the sub-mode word — the natural CLI ergonomics.
fn scan_output_mode_flag(args: &[String]) -> OutputMode {
    for arg in args.iter().skip(2) {
        if arg == "--output=json" {
            return OutputMode::Json;
        }
        if arg == "--output=jsonl" {
            return OutputMode::Jsonl;
        }
        if let Some(rest) = arg.strip_prefix("--output=") {
            unknown_output_mode(rest);
        }
    }
    OutputMode::Text
}

fn parse_doc_command(args: &[String]) -> Command {
    let mut std = false;
    let mut out = None;
    let mut it = args.iter().skip(2);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--std" => std = true,
            "--out" => match it.next() {
                Some(dir) => out = Some(dir.clone()),
                None => {
                    eprintln!("error: `--out` takes a directory");
                    process::exit(1);
                }
            },
            flag if flag.starts_with('-') => {
                eprintln!(
                    "error: unknown flag '{flag}'{} for `karac doc`",
                    unknown_flag_suffix(flag, DOC_FLAGS)
                );
                process::exit(1);
            }
            other => {
                eprintln!("error: unexpected argument '{other}' for `karac doc`");
                process::exit(1);
            }
        }
    }
    Command::Doc { std, out }
}

fn parse_clean_command(args: &[String]) -> Command {
    let mut global = false;
    for arg in args.iter().skip(2) {
        match arg.as_str() {
            "--global" => global = true,
            flag if flag.starts_with('-') => {
                eprintln!(
                    "error: unknown flag '{flag}'{} for `karac clean`",
                    unknown_flag_suffix(flag, CLEAN_FLAGS)
                );
                process::exit(1);
            }
            other => {
                eprintln!("error: unexpected argument '{other}' for `karac clean`");
                process::exit(1);
            }
        }
    }
    Command::Clean { global }
}

fn parse_install_command(args: &[String]) -> Command {
    // `karac install <bin-spec>` takes a single positional. The spec is
    // re-parsed downstream against the manifest dependency-entry shape
    // (`path = "..."` / `git = "..."` / bare registry reference). Here
    // we just lift it off the command line.
    let mut spec: Option<String> = None;
    for arg in args.iter().skip(2) {
        match arg.as_str() {
            flag if flag.starts_with("--") => {
                eprintln!(
                    "error: unknown flag '{flag}'{} for `karac install`",
                    unknown_flag_suffix(flag, INSTALL_FLAGS)
                );
                process::exit(1);
            }
            other => {
                if spec.is_some() {
                    eprintln!("error: `karac install` takes exactly one <bin-spec> argument");
                    process::exit(1);
                }
                spec = Some(other.to_string());
            }
        }
    }
    let Some(spec) = spec else {
        eprintln!("error: `karac install` requires a <bin-spec> argument");
        eprintln!("       e.g. `karac install path=./tools/my-tool`");
        process::exit(1);
    };
    Command::Install { spec }
}

fn parse_vendor_command(args: &[String]) -> Command {
    let mut no_proxy = false;
    for arg in args.iter().skip(2) {
        match arg.as_str() {
            "--no-proxy" => no_proxy = true,
            flag if flag.starts_with("--") => {
                eprintln!(
                    "error: unknown flag '{flag}'{} for `karac vendor`",
                    unknown_flag_suffix(flag, VENDOR_FLAGS)
                );
                process::exit(1);
            }
            other => {
                eprintln!("error: `karac vendor` takes no positional arguments (got '{other}')");
                process::exit(1);
            }
        }
    }
    Command::Vendor { no_proxy }
}

fn parse_update_command(args: &[String]) -> Command {
    // `karac update [<pkg>] [--output=json|jsonl] [--no-proxy]` — at most
    // one positional. Slice 1 of line 843 parses both forms; slice 2
    // wires the surgical <pkg> validation against the resolution.
    let mut package: Option<String> = None;
    let mut output = OutputMode::Text;
    let mut no_proxy = false;
    for arg in args.iter().skip(2) {
        if arg == "--output=json" {
            output = OutputMode::Json;
        } else if arg == "--output=jsonl" {
            output = OutputMode::Jsonl;
        } else if arg == "--no-proxy" {
            no_proxy = true;
        } else if let Some(rest) = arg.strip_prefix("--output=") {
            unknown_output_mode(rest);
        } else if arg.starts_with("--") {
            eprintln!(
                "error: unknown flag '{arg}'{} for `karac update`",
                unknown_flag_suffix(arg, UPDATE_FLAGS)
            );
            process::exit(1);
        } else if package.is_some() {
            eprintln!("error: `karac update` takes at most one <pkg> argument");
            process::exit(1);
        } else {
            package = Some(arg.clone());
        }
    }
    Command::Update {
        package,
        output,
        no_proxy,
    }
}

fn parse_resolve_command(args: &[String]) -> Command {
    // `karac resolve [--output=json|jsonl] [--offline] [--no-proxy]` — no
    // positionals (it resolves the current project). Read-only: prints the
    // resolution graph without rewriting kara.lock.
    let mut output = OutputMode::Text;
    let mut offline = false;
    let mut no_proxy = false;
    for arg in args.iter().skip(2) {
        if arg == "--output=json" {
            output = OutputMode::Json;
        } else if arg == "--output=jsonl" {
            output = OutputMode::Jsonl;
        } else if arg == "--offline" {
            offline = true;
        } else if arg == "--no-proxy" {
            no_proxy = true;
        } else if let Some(rest) = arg.strip_prefix("--output=") {
            unknown_output_mode(rest);
        } else if arg.starts_with("--") {
            eprintln!(
                "error: unknown flag '{arg}'{} for `karac resolve`",
                unknown_flag_suffix(arg, RESOLVE_FLAGS)
            );
            process::exit(1);
        } else {
            eprintln!("error: `karac resolve` takes no positional arguments (got '{arg}')");
            process::exit(1);
        }
    }
    Command::Resolve {
        output,
        offline,
        no_proxy,
    }
}

/// Try to consume a lint-level CLI flag at `args[*i]`. Returns
/// `true` (and advances `*i` past any next-arg the flag pulled in)
/// when the arg was a lint flag; `false` otherwise so the caller's
/// loop can try other arms.
///
/// Slice 4b polish — recognised forms (per
/// `design.md § Lint Level Attributes`):
///
/// - `-A NAME` / `-A=NAME` → record `NAME → Allow`
/// - `-W NAME` / `-W=NAME` → record `NAME → Warn`
/// - `-D NAME` / `-D=NAME` → record `NAME → Deny`
/// - `-F NAME` / `-F=NAME` → record `NAME → Deny` *and* mark
///   `NAME` forbidden (rejects inner `#[allow(NAME)]`)
/// - `-D warnings` / `-D=warnings` → set `deny_warnings` catch-all
///   (every default-`Warn` lint promotes to `Deny`); no per-name
///   entry is recorded so later `-A NAME` flags can re-suppress
///
/// Repeated flags for the same name are last-write-wins (matches
/// Rust's behavior). An unknown lint name warns on stderr and is
/// otherwise inert (no emission site queries the name); `-F` for an
/// unknown name is still load-bearing because inner `#[allow(NAME)]`
/// rejection is name-based, not registry-gated.
pub(super) fn try_consume_lint_flag(
    args: &[String],
    i: &mut usize,
    overrides: &mut crate::lints::CliLintOverrides,
) -> bool {
    let arg = args[*i].clone();

    // Pattern 1: bare flag with value as next arg ("-A name").
    let bare = match arg.as_str() {
        "-A" => Some((crate::lints::LintLevel::Allow, false)),
        "-W" => Some((crate::lints::LintLevel::Warn, false)),
        "-D" => Some((crate::lints::LintLevel::Deny, false)),
        "-F" => Some((crate::lints::LintLevel::Deny, true)),
        _ => None,
    };
    if let Some((level, is_forbid)) = bare {
        *i += 1;
        let Some(name) = args.get(*i) else {
            eprintln!(
                "error: `{arg}` requires a lint name (e.g. `{arg} deprecated`{})",
                if arg == "-D" { " or `-D warnings`" } else { "" },
            );
            process::exit(1);
        };
        apply_lint_flag(overrides, level, is_forbid, name);
        return true;
    }

    // Pattern 2: joined flag ("-A=name").
    for (prefix, level, is_forbid) in [
        ("-A=", crate::lints::LintLevel::Allow, false),
        ("-W=", crate::lints::LintLevel::Warn, false),
        ("-D=", crate::lints::LintLevel::Deny, false),
        ("-F=", crate::lints::LintLevel::Deny, true),
    ] {
        if let Some(name) = arg.strip_prefix(prefix) {
            if name.is_empty() {
                eprintln!(
                    "error: `{prefix}` requires a lint name (e.g. `{prefix}deprecated`{})",
                    if prefix == "-D=" {
                        " or `-D=warnings`"
                    } else {
                        ""
                    },
                );
                process::exit(1);
            }
            apply_lint_flag(overrides, level, is_forbid, name);
            return true;
        }
    }
    false
}

fn apply_lint_flag(
    overrides: &mut crate::lints::CliLintOverrides,
    level: crate::lints::LintLevel,
    is_forbid: bool,
    name: &str,
) {
    // A flag naming no lint is the `unknown_lint` warning, as an attribute
    // naming one is (design.md § Lint levels); it was accepted silently, so a
    // misspelt `-D` gated nothing (B-2026-11-05-17). On stderr: stdout is the
    // JSON document's.
    if name != "warnings" && crate::lints::lint_by_name(name).is_none() {
        let flag = match (level, is_forbid) {
            (_, true) => "-F",
            (crate::lints::LintLevel::Allow, _) => "-A",
            (crate::lints::LintLevel::Warn, _) => "-W",
            _ => "-D",
        };
        let close = crate::lints::close_lint_name(name)
            .map(|candidate| format!("; did you mean `{candidate}`?"))
            .unwrap_or_default();
        eprintln!(
            "warning[unknown_lint]: `{flag} {name}` names no lint the compiler knows{close}; \
             `karac lint --list` lists them"
        );
    }
    // `-D warnings` is the catch-all: promote every default-Warn
    // lint to Deny. Stored as a separate flag so a later `-A NAME`
    // can re-suppress an explicitly allowed lint (per-name beats
    // catch-all). No per-name entry under `"warnings"` because the
    // name isn't a real lint and would otherwise live inertly in
    // the levels map.
    if name == "warnings" && level == crate::lints::LintLevel::Deny && !is_forbid {
        overrides.deny_warnings = true;
        return;
    }
    overrides.levels.insert(name.to_string(), level);
    if is_forbid {
        overrides.forbidden.insert(name.to_string());
    }
}

/// Parse the comma-separated profile list passed to `--profiles=...`.
/// `all` expands to every known profile in canonical order. Empty entries
/// (e.g. trailing comma) are rejected. Unknown profile names abort with a
/// hint listing the supported set so a typo doesn't silently fall through.
fn parse_profiles_arg(spec: &str) -> Vec<crate::manifest::CompileProfile> {
    use crate::manifest::CompileProfile;
    if spec.is_empty() {
        eprintln!("error: --profiles requires at least one profile name (e.g. --profiles=all or --profiles=embedded,kernel)");
        process::exit(1);
    }
    if spec == "all" {
        return vec![
            CompileProfile::Default,
            CompileProfile::Embedded,
            CompileProfile::Kernel,
        ];
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in spec.split(',') {
        let name = raw.trim();
        if name.is_empty() {
            eprintln!("error: --profiles entry must not be empty (got '{spec}')");
            process::exit(1);
        }
        let Some(p) = CompileProfile::parse(name) else {
            eprintln!(
                "error: unknown profile '{name}'. Supported: default, embedded, kernel, all."
            );
            process::exit(1);
        };
        // De-duplicate while preserving the user's order — running the same
        // profile twice would otherwise produce identical grouped diagnostics.
        if seen.insert(p) {
            out.push(p);
        }
    }
    out
}

fn parse_run_example_command(args: &[String]) -> Command {
    let mut name: Option<String> = None;
    let mut output = OutputMode::Text;
    let mut sequential = false;
    let mut lint_overrides = crate::lints::CliLintOverrides::default();
    let mut i = 2usize;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--example" {
            i += 1;
            name = Some(args.get(i).cloned().unwrap_or_else(|| {
                eprintln!("error: --example requires a name argument");
                process::exit(1);
            }));
        } else if arg == "--output=json" {
            output = OutputMode::Json;
        } else if arg == "--output=jsonl" {
            output = OutputMode::Jsonl;
        } else if arg == "--sequential" {
            sequential = true;
        } else if arg == "--legacy" {
            legacy_removed();
        } else if let Some(rest) = arg.strip_prefix("--output=") {
            unknown_output_mode(rest);
        } else if try_consume_lint_flag(args, &mut i, &mut lint_overrides) {
            // consumed
        } else if arg.starts_with('-') {
            eprintln!(
                "error: unknown flag '{arg}'{} for `karac run --example`",
                unknown_flag_suffix(arg, RUN_EXAMPLE_FLAGS)
            );
            process::exit(1);
        } else {
            eprintln!("error: unexpected argument '{arg}' (use --example NAME to specify which example to run)");
            process::exit(1);
        }
        i += 1;
    }
    let name = name.unwrap_or_else(|| {
        eprintln!("error: --example requires a name argument");
        process::exit(1);
    });
    Command::RunExample {
        name,
        output,
        sequential,
        lint_overrides,
    }
}

fn parse_test_command(args: &[String]) -> Command {
    let mut filter: Option<String> = None;
    let mut all = false;
    let mut interp = false;
    for arg in args.iter().skip(2) {
        match arg.as_str() {
            "--all" => all = true,
            "--legacy" => legacy_removed(),
            // `--interp`: force the interpreter over the default JIT executor
            // (LLJIT Slice 5). Parsed on every build for CLI uniformity; only
            // consulted under `--features llvm` (see `cmd_test`).
            "--interp" => interp = true,
            // The runner writes JSONL whatever is asked: `--output=jsonl`
            // names the default, and `--output=json` is accepted as `karac
            // run`'s is, since design.md § 17's panic record promises both
            // (B-2026-11-21-94). A text mode is not there yet (§ 14).
            "--output=jsonl" | "--output=json" => {}
            flag if flag.starts_with("--output") => {
                eprintln!(
                    "error: `karac test` writes JSONL (design.md § 14); `{flag}` is not an output it has: \
                     use `--output=jsonl` or leave the flag out"
                );
                process::exit(1);
            }
            flag if flag.starts_with("--") => {
                eprintln!(
                    "error: unknown flag '{flag}'{} for `karac test`",
                    unknown_flag_suffix(flag, TEST_FLAGS)
                );
                process::exit(1);
            }
            substring => {
                if filter.is_some() {
                    eprintln!("error: `karac test` takes at most one positional substring filter");
                    process::exit(1);
                }
                filter = Some(substring.to_string());
            }
        }
    }
    Command::Test {
        filter,
        all,
        interp,
    }
}

fn parse_repl_command(args: &[String]) -> Command {
    let mut auto_clone = false;
    let mut interp = false;
    for arg in args.iter().skip(2) {
        match arg.as_str() {
            "--auto-clone" => auto_clone = true,
            "--legacy" => legacy_removed(),
            // `--interp`: force the interpreter over the default JIT backend
            // (LLJIT Slice 5). Parsed on every build; a no-op without `llvm`.
            "--interp" => interp = true,
            flag if flag.starts_with("--") || flag.starts_with('-') => {
                eprintln!(
                    "error: unknown flag '{flag}'{} for `karac repl`",
                    unknown_flag_suffix(flag, REPL_FLAGS)
                );
                process::exit(1);
            }
            other => {
                eprintln!("error: `karac repl` takes no positional arguments (got '{other}')");
                process::exit(1);
            }
        }
    }
    Command::Repl { auto_clone, interp }
}

fn parse_init_command(args: &[String]) -> Command {
    let mut directory: Option<String> = None;
    let mut bin = false;
    let mut lib = false;
    let mut backend = false;
    let mut cli = false;
    let mut force = false;
    for arg in args.iter().skip(2) {
        match arg.as_str() {
            "--bin" => bin = true,
            "--lib" => lib = true,
            // design.md §4 (7ac213a162): `karac init` takes `karac new`'s
            // scaffolds too, `--cli` among them (B-2026-11-06-23).
            "--cli" => cli = true,
            // Phase-8 line 63 — `--backend` extends `karac init`'s
            // template menu so users who prefer the bare-cwd init
            // form can opt into the std.http server skeleton too.
            // `karac new <name>` uses the same template by default.
            "--backend" => backend = true,
            "--force" => force = true,
            flag if flag.starts_with("--") => {
                eprintln!(
                    "error: unknown flag '{flag}'{} for `karac init`",
                    unknown_flag_suffix(flag, INIT_FLAGS)
                );
                process::exit(1);
            }
            name => {
                if directory.is_some() {
                    eprintln!("error: `karac init` takes at most one positional argument");
                    process::exit(1);
                }
                directory = Some(name.to_string());
            }
        }
    }
    // Mutual-exclusion check across all three template flags. The
    // legacy two-flag pair (`--bin` / `--lib`) used a simple bool
    // pair; now that there are three, count how many were passed.
    let flag_count = (bin as u8) + (lib as u8) + (backend as u8) + (cli as u8);
    if flag_count > 1 {
        eprintln!("error: --bin, --lib, --backend and --cli are mutually exclusive");
        process::exit(1);
    }
    // `--bin` is the default for `karac init` per CR-36 T1 (back-compat
    // — existing users that ran `karac init` with no template flag must
    // continue to get the hello-world skeleton). The new `karac new`
    // command defaults to `--backend` instead.
    let template = if lib {
        Template::Lib
    } else if backend {
        Template::Backend
    } else if cli {
        Template::Cli
    } else {
        Template::Bin
    };
    Command::Init {
        directory,
        template,
        force,
    }
}

/// Phase-8 line 63 — `karac new <name>` (positional name required;
/// scaffolds into `./<name>/`). Mirrors `cargo new` vs `cargo init`:
/// `karac init` initializes the current directory, `karac new`
/// creates a fresh one. Default template is `--backend` (the v1
/// backend-first positioning); `--lib` / `--cli` select the other
/// flavors; `--data` reserved for the Kafka pipeline scaffold once
/// that surface ships (phase-8 deferred, see line 63 sub-entries).
fn parse_new_command(args: &[String]) -> Command {
    let mut directory: Option<String> = None;
    let mut backend = false;
    let mut lib = false;
    let mut cli = false;
    let mut force = false;
    for arg in args.iter().skip(2) {
        match arg.as_str() {
            "--backend" => backend = true,
            "--lib" => lib = true,
            // `--cli`: a command-line tool that reads a file, with a
            // provider fake in its tests (`Template::Cli`).
            "--cli" => cli = true,
            "--data" => {
                // Reserved for the Kafka consumer + processor + sink
                // scaffold per line 63. The runtime has no Kafka client
                // today; ship the flag in the parser with a structured
                // diagnostic instead of "unknown flag" so future users
                // get a "this is planned, just not yet" signal.
                eprintln!(
                    "error: `karac new --data` is reserved for a data-pipeline scaffold that \
                     is not in this release. Use `--backend` for the HTTP server skeleton \
                     or `--cli` for a command-line tool."
                );
                process::exit(1);
            }
            "--force" => force = true,
            flag if flag.starts_with("--") => {
                eprintln!(
                    "error: unknown flag '{flag}'{} for `karac new`",
                    unknown_flag_suffix(flag, NEW_FLAGS)
                );
                process::exit(1);
            }
            name => {
                if directory.is_some() {
                    eprintln!("error: `karac new` takes at most one positional argument");
                    process::exit(1);
                }
                directory = Some(name.to_string());
            }
        }
    }
    if directory.is_none() {
        eprintln!(
            "error: `karac new` requires a project name argument \
             (use `karac init` to scaffold into the current directory)"
        );
        process::exit(1);
    }
    let flag_count = (backend as u8) + (lib as u8) + (cli as u8);
    if flag_count > 1 {
        eprintln!("error: --backend, --lib, and --cli are mutually exclusive");
        process::exit(1);
    }
    // `--backend` is the default per phase-8 line 63's
    // "default-being-backend reinforces the positioning at the
    // friction-zero entry point" framing.
    let template = if lib {
        Template::Lib
    } else if cli {
        Template::Cli
    } else {
        Template::Backend
    };
    Command::Init {
        directory,
        template,
        force,
    }
}

/// Parser for `karac lint --list [--output=json]` (B-2026-10-30-22).
fn parse_lint_command(args: &[String]) -> Command {
    let mut list = false;
    let mut output = OutputMode::Text;
    for arg in args.iter().skip(2) {
        match arg.as_str() {
            "--list" => list = true,
            "--output=json" => output = OutputMode::Json,
            other => {
                eprintln!(
                    "error: unexpected argument '{other}'{} for `karac lint`",
                    unknown_flag_suffix(other, &["--list", "--output"])
                );
                eprintln!("  help: `karac lint --list` lists every lint and its default level");
                process::exit(1);
            }
        }
    }
    if !list {
        eprintln!("error: `karac lint` needs `--list`");
        eprintln!("  help: `karac lint --list` lists every lint and its default level");
        process::exit(1);
    }
    Command::LintList { output }
}

/// Parser for `karac migrate shared-to-par <Type> [<file>] [--apply] [--force] [--no-atomic]`.
/// `<file>` is optional: when present, single-file mode runs against just
/// that path; when omitted, project-mode discovers `kara.toml` and walks
/// every module under `src/`. The L215c Atomic[T] heuristic is on by
/// default in project-mode: each mut field is classified as Atomic[T]
/// (every observed write is bare `=` AND T is in the lock-free Copy set)
/// or Mutex[T] (anything else). `--no-atomic` opts out, restoring the
/// L215a–b4 all-Mutex behavior. `--atomic` is still accepted as an
/// explicit (now redundant) opt-in. Single-file mode always emits
/// all-Mutex regardless of the flags (no workspace visibility for the
/// classifier). Only the `shared-to-par` migration kind is in scope
/// today; future kinds (e.g. `plain-to-par`) would extend the
/// positional-kind argument here.
fn parse_migrate_command(args: &[String]) -> Command {
    if args.len() < 3 {
        eprintln!(
            "error: `karac migrate` requires a migration kind (try `karac migrate shared-to-par <Type>`)"
        );
        process::exit(1);
    }
    let kind = args[2].as_str();
    if kind != "shared-to-par" {
        eprintln!("error: unknown migration kind '{kind}' (supported: shared-to-par)");
        process::exit(1);
    }
    let mut type_name: Option<String> = None;
    let mut file: Option<String> = None;
    let mut apply = false;
    let mut force = false;
    let mut atomic = true;
    for arg in args.iter().skip(3) {
        match arg.as_str() {
            "--apply" => apply = true,
            "--force" => force = true,
            "--atomic" => atomic = true,
            "--no-atomic" => atomic = false,
            flag if flag.starts_with("--") => {
                eprintln!(
                    "error: unknown flag '{flag}'{} for `karac migrate`",
                    unknown_flag_suffix(flag, MIGRATE_FLAGS)
                );
                process::exit(1);
            }
            other if other.ends_with(".kara") => {
                if file.is_some() {
                    eprintln!("error: `karac migrate` takes at most one file argument");
                    process::exit(1);
                }
                file = Some(other.to_string());
            }
            other => {
                if type_name.is_some() {
                    eprintln!(
                        "error: `karac migrate shared-to-par` takes a single type name (got '{other}' after type was already set)"
                    );
                    process::exit(1);
                }
                type_name = Some(other.to_string());
            }
        }
    }
    let Some(type_name) = type_name else {
        eprintln!(
            "error: missing type name for `karac migrate shared-to-par` (try `karac migrate shared-to-par Elevator`)"
        );
        process::exit(1);
    };
    Command::Migrate {
        type_name,
        apply,
        force,
        file,
        atomic,
    }
}

fn parse_fix_command(args: &[String]) -> Command {
    let mut file: Option<String> = None;
    let mut dry_run = false;
    // `-A` / `-W` / `-D` / `-F NAME`, as `karac check` takes them: `fix`
    // applies the fixes of the diagnostics `check` with the same flags
    // reports, and no others (B-2026-11-20-68).
    let mut lint_overrides = crate::lints::CliLintOverrides::default();
    let mut i = 2;
    while i < args.len() {
        if try_consume_lint_flag(args, &mut i, &mut lint_overrides) {
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "--dry-run" | "-n" => dry_run = true,
            flag if flag.starts_with('-') => {
                eprintln!(
                    "error: unknown flag '{flag}'{} for `karac fix`",
                    unknown_flag_suffix(flag, FIX_FLAGS)
                );
                process::exit(1);
            }
            other => {
                if file.is_some() {
                    eprintln!("error: `karac fix` takes at most one file argument");
                    process::exit(1);
                }
                file = Some(other.to_string());
            }
        }
        i += 1;
    }
    // No file: the package around the working directory (B-2026-10-30-28).
    Command::Fix {
        file,
        dry_run,
        lint_overrides,
    }
}

/// Parser for `karac debug <crash.json> [--output=json|text]`. The positional
/// is a JSON file path or `-` for stdin. `--output=text` (default) renders the
/// human-readable report; `--output=json` re-emits the structured JSON.
fn parse_debug_command(args: &[String]) -> Command {
    let mut input: Option<String> = None;
    let mut output = OutputMode::Text;
    for arg in args.iter().skip(2) {
        match arg.as_str() {
            "--output=json" => output = OutputMode::Json,
            "--output=text" => output = OutputMode::Text,
            // `-` is the stdin sentinel, not a flag — accept it as the input.
            "-" => {
                if input.is_some() {
                    eprintln!("error: `karac debug` takes at most one input argument");
                    process::exit(1);
                }
                input = Some("-".to_string());
            }
            flag if flag.starts_with("--") => {
                eprintln!(
                    "error: unknown flag '{flag}'{} for `karac debug`",
                    unknown_flag_suffix(flag, DEBUG_FLAGS)
                );
                process::exit(1);
            }
            other => {
                if input.is_some() {
                    eprintln!("error: `karac debug` takes at most one input argument");
                    process::exit(1);
                }
                input = Some(other.to_string());
            }
        }
    }
    let Some(input) = input else {
        eprintln!("error: `karac debug` requires a crash-report file (or `-` for stdin)");
        process::exit(1);
    };
    Command::Debug { input, output }
}

/// Parser for `karac catalog <file.kara>`. Takes a single positional file
/// argument and rejects any flags — JSONL output is the only mode (no
/// `--output=text` form), so there is nothing to switch.
fn parse_catalog_command(args: &[String]) -> Command {
    let mut file: Option<String> = None;
    for arg in args.iter().skip(2) {
        if arg.starts_with('-') {
            eprintln!(
                "error: unknown flag '{arg}'{} for `karac catalog`",
                unknown_flag_suffix(arg, CATALOG_FLAGS)
            );
            process::exit(1);
        }
        if file.is_some() {
            eprintln!("error: `karac catalog` takes a single file argument");
            process::exit(1);
        }
        file = Some(arg.clone());
    }
    let Some(file) = file else {
        eprintln!("error: missing file argument for `karac catalog`");
        process::exit(1);
    };
    Command::Catalog { file }
}

/// Parser for `karac explain <NAME> [--format=FMT]` and its explicit
/// flag forms (`--concept=NAME`, `--class=NAME`, `--code=NAME`).
/// At most one target may be given. `--format` defaults to `text`;
/// `--format=json` opts into the machine-consumable shape minted by
/// line 619 slice 3. The target *name* itself is validated at render
/// time so the supported-set message lives in one place
/// (`src/cli/explain.rs`).
///
/// The bare positional form exists because the flags-only surface
/// dead-ended the agent loop it was built for: `karac check
/// --output=json` reports `"code": "E0200"`, and the obvious next
/// call — `karac explain E0200` — used to exit 1 with "unexpected
/// argument". A positional token is classified by shape, so all
/// three of `karac explain closures`, `karac explain TYPE_MISMATCH`,
/// and `karac explain E0200` resolve without the caller having to
/// know which taxonomy the token belongs to. The explicit flags stay
/// as the unambiguous form (and the only way to force a taxonomy
/// when a name is shaped like another's).
fn parse_explain_command(args: &[String]) -> Command {
    let mut concept: Option<String> = None;
    let mut class: Option<String> = None;
    let mut code: Option<String> = None;
    let mut positional: Option<String> = None;
    let mut format: Option<crate::cli::ExplainFormat> = None;
    for arg in args.iter().skip(2) {
        if let Some(rest) = arg.strip_prefix("--concept=") {
            if rest.is_empty() {
                eprintln!("error: --concept requires a name (e.g. --concept=closures)");
                process::exit(1);
            }
            if concept.is_some() {
                eprintln!("error: --concept may only be specified once");
                process::exit(1);
            }
            concept = Some(rest.to_string());
        } else if let Some(rest) = arg.strip_prefix("--class=") {
            if rest.is_empty() {
                eprintln!("error: --class requires a name (e.g. --class=TYPE_MISMATCH)");
                process::exit(1);
            }
            if class.is_some() {
                eprintln!("error: --class may only be specified once");
                process::exit(1);
            }
            class = Some(rest.to_string());
        } else if let Some(rest) = arg.strip_prefix("--code=") {
            if rest.is_empty() {
                eprintln!("error: --code requires a diagnostic code (e.g. --code=E0200)");
                process::exit(1);
            }
            if code.is_some() {
                eprintln!("error: --code may only be specified once");
                process::exit(1);
            }
            code = Some(rest.to_string());
        } else if let Some(rest) = arg.strip_prefix("--format=") {
            if format.is_some() {
                eprintln!("error: --format may only be specified once");
                process::exit(1);
            }
            format = Some(match rest {
                "text" => crate::cli::ExplainFormat::Text,
                "json" => crate::cli::ExplainFormat::Json,
                other => {
                    eprintln!("error: unknown --format value '{other}' (supported: text, json)");
                    process::exit(1);
                }
            });
        } else if arg.starts_with('-') {
            eprintln!(
                "error: unknown flag '{arg}'{} for `karac explain`",
                unknown_flag_suffix(arg, EXPLAIN_FLAGS)
            );
            process::exit(1);
        } else {
            if positional.is_some() {
                eprintln!(
                    "error: `karac explain` takes at most one name (got '{}' and '{arg}')",
                    positional.as_deref().unwrap_or_default(),
                );
                process::exit(1);
            }
            positional = Some(arg.to_string());
        }
    }
    let explicit = [
        concept.as_ref().map(|c| ("--concept", c)),
        class.as_ref().map(|c| ("--class", c)),
        code.as_ref().map(|c| ("--code", c)),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    if explicit.len() > 1 {
        let names = explicit
            .iter()
            .map(|(flag, _)| *flag)
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!("error: {names} are mutually exclusive");
        process::exit(1);
    }
    if !explicit.is_empty() && positional.is_some() {
        eprintln!(
            "error: `karac explain` takes either a bare name or one of --concept / --class / --code, not both"
        );
        process::exit(1);
    }
    let target = if let Some(c) = concept {
        crate::cli::ExplainTarget::Concept(c)
    } else if let Some(c) = class {
        crate::cli::ExplainTarget::Class(c)
    } else if let Some(c) = code {
        crate::cli::ExplainTarget::Code(c)
    } else if let Some(name) = positional {
        classify_explain_name(&name)
    } else {
        eprintln!(
            "error: `karac explain` requires a name (e.g. `karac explain closures`, `karac explain TYPE_MISMATCH`, `karac explain E0200`)"
        );
        process::exit(1);
    };
    let format = format.unwrap_or(crate::cli::ExplainFormat::Text);
    Command::Explain { target, format }
}

/// Classify a bare `karac explain <NAME>` token into its taxonomy by
/// shape. The three namespaces are disjoint in practice, so the token
/// itself says which one it belongs to:
///
/// * `E0200` / `W0244` — a diagnostic code: one leading `E`/`W`, then
///   digits. This is the form structured diagnostics report.
/// * `TYPE_MISMATCH` — a diagnostic class: UPPER_SNAKE, the wire form
///   of [`DiagnosticClass::as_str`](crate::diagnostic_class::DiagnosticClass::as_str).
/// * anything else — a concept page name (`closures`), which are
///   lower-case by convention.
///
/// Misclassification is not silent: each arm's renderer reports the
/// namespace it searched and lists that namespace's supported set, so
/// a typo'd class name says "unknown diagnostic class" rather than
/// falling through to a confusing concept-page error.
fn classify_explain_name(name: &str) -> crate::cli::ExplainTarget {
    // `a.kara.top`: an item of a source file.
    if let Some((file, item)) = crate::cli::explain_item_target(name) {
        return crate::cli::ExplainTarget::Item {
            file: file.to_string(),
            item: item.to_string(),
        };
    }
    let is_code = {
        // ANY uppercase letter followed by digits, not just `E` / `W`. The
        // ownership notes are `N05xx` and the FFI lint hint is `L0001`, and
        // while only `E` / `W` were accepted those fell through to the CLASS
        // arm below and were rejected as "unknown diagnostic class 'N0503'" —
        // cataloguing them was not enough on its own (B-2026-08-20-31).
        // A class name is UPPER_SNAKE and always has a non-digit after its
        // first character, so it cannot be caught by this arm.
        let mut chars = name.chars();
        matches!(chars.next(), Some(c) if c.is_ascii_uppercase())
            && !name[1..].is_empty()
            && chars.all(|c| c.is_ascii_digit())
    };
    if is_code || crate::cli::explain::is_symbolic_code(name) {
        return crate::cli::ExplainTarget::Code(name.to_string());
    }
    // `e0500` / `e_not_cross_task`: a catalogued code typed in lower case
    // (B-2026-11-07-47). Only a code the catalogue holds is read this way, so
    // a concept name is never taken for one.
    let upper = name.to_ascii_uppercase();
    if upper != name && crate::cli::explain::is_catalogued_code(&upper) {
        return crate::cli::ExplainTarget::Code(upper);
    }
    let is_class = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if is_class {
        return crate::cli::ExplainTarget::Class(name.to_string());
    }
    crate::cli::ExplainTarget::Concept(name.to_string())
}

fn parse_query_command(args: &[String]) -> Command {
    // `karac query queries` with no target reports the package in this
    // directory, as design.md § Compiler query API writes it: its
    // src/main.kara, or src/lib.kara for a library (B-2026-11-05-29).
    if args.len() == 3 && args[2] == "queries" {
        let entry = std::env::current_dir().ok().and_then(|cwd| {
            let root = crate::manifest::discover_project_root(&cwd)?;
            let src = root.join("src");
            let entry = [src.join("main.kara"), src.join("lib.kara")]
                .into_iter()
                .find(|p| p.is_file())?;
            let shown = entry.strip_prefix(&cwd).unwrap_or(&entry).to_path_buf();
            Some(shown.to_string_lossy().into_owned())
        });
        let Some(file) = entry else {
            eprintln!(
                "error: `karac query queries` with no target reports the package in this \
                 directory, and there is none here (no kara.toml with a src/main.kara or \
                 src/lib.kara); give a file: `karac query queries <file>.kara`"
            );
            process::exit(1);
        };
        return Command::Query {
            kind: QueryKind::Queries,
            file,
            function: String::new(),
        };
    }
    if args.len() < 4 {
        eprintln!(
            "Usage: karac query <effects|ownership|concurrency|cost-summary|attributes|queries|monomorphization|affected-by> [flags] <target>"
        );
        eprintln!("       <target> is `<file>.<function>` for the per-function kinds,");
        eprintln!("                or `<file>` for effects, concurrency (whole-program), cost-summary, attributes, queries, and monomorphization,");
        eprintln!(
            "                and `queries` with no target reports the package in this directory,"
        );
        eprintln!("                or `<file>[:<line>|<line>-<line>|<fn>]` for affected-by.");
        eprintln!("       attributes accepts `--tool=PREFIX` to filter by first-segment match.");
        eprintln!(
            "       affected-by accepts `--tests-only` and `--direction=callers|callees|all`."
        );
        process::exit(1);
    }
    // The `attributes` and `affected-by` kinds accept flags before
    // the target — collect them so the target is whatever comes
    // next. The per-function and cost-summary kinds don't accept
    // flags today.
    let kind_str = args[2].as_str();
    let mut tool_prefix: Option<String> = None;
    let mut tests_only = false;
    let mut direction = crate::cli::AffectedByDirection::All;
    let mut target_idx = 3;
    if kind_str == "attributes" {
        while target_idx < args.len() {
            let a = &args[target_idx];
            if let Some(rest) = a.strip_prefix("--tool=") {
                tool_prefix = Some(rest.to_string());
                target_idx += 1;
            } else if a == "--tool" {
                if target_idx + 1 >= args.len() {
                    eprintln!("error: `--tool` flag requires a value");
                    process::exit(1);
                }
                tool_prefix = Some(args[target_idx + 1].clone());
                target_idx += 2;
            } else {
                break;
            }
        }
        if target_idx >= args.len() {
            eprintln!("error: `karac query attributes` requires a file target");
            process::exit(1);
        }
    } else if kind_str == "affected-by" {
        // Allow flags interspersed with the positional target — the
        // user can write either `--tests-only foo.kara:bar` or
        // `foo.kara:bar --tests-only`. Walk every arg from index 3
        // onward, classifying flags into the slot above and the
        // last non-flag arg into the target.
        let mut positional: Option<String> = None;
        let mut idx = 3;
        while idx < args.len() {
            let a = &args[idx];
            if a == "--tests-only" {
                tests_only = true;
            } else if let Some(rest) = a.strip_prefix("--direction=") {
                direction = match rest {
                    "callers" => crate::cli::AffectedByDirection::Callers,
                    "callees" => crate::cli::AffectedByDirection::Callees,
                    "all" => crate::cli::AffectedByDirection::All,
                    other => {
                        eprintln!(
                            "error: unknown --direction value '{other}' (supported: callers, callees, all)"
                        );
                        process::exit(1);
                    }
                };
            } else if a.starts_with("--") {
                eprintln!(
                    "error: unknown flag '{a}'{} for `karac query affected-by`",
                    unknown_flag_suffix(a, QUERY_AFFECTED_FLAGS)
                );
                process::exit(1);
            } else if positional.is_some() {
                eprintln!("error: `karac query affected-by` takes a single target");
                process::exit(1);
            } else {
                positional = Some(a.clone());
            }
            idx += 1;
        }
        let Some(raw) = positional else {
            eprintln!("error: `karac query affected-by` requires a target");
            process::exit(1);
        };
        let (file, target_spec) = parse_affected_by_target(&raw);
        return Command::Query {
            kind: QueryKind::AffectedBy {
                target: target_spec,
                tests_only,
                direction,
            },
            file,
            function: String::new(),
        };
    }
    let kind = match kind_str {
        "effects" => QueryKind::Effects,
        "ownership" => QueryKind::Ownership,
        "concurrency" => QueryKind::Concurrency,
        "cost-summary" => QueryKind::CostSummary,
        "attributes" => QueryKind::Attributes { tool_prefix },
        "queries" => QueryKind::Queries,
        "monomorphization" => QueryKind::Monomorphization,
        // `affected-by` returns via the dedicated branch above and
        // never reaches this match arm.
        other => {
            eprintln!(
                "error: unknown query kind '{other}'{}. Use 'effects', 'ownership', 'concurrency', 'cost-summary', 'attributes', 'queries', 'monomorphization', or 'affected-by'.",
                did_you_mean(
                    other,
                    &[
                        "effects",
                        "ownership",
                        "concurrency",
                        "cost-summary",
                        "attributes",
                        "queries",
                        "monomorphization",
                        "affected-by",
                    ],
                )
            );
            process::exit(1);
        }
    };
    let target = &args[target_idx];
    // cost-summary, attributes, and queries take a bare file path. The
    // other kinds parse `file.function`.
    let (file, function) = match &kind {
        QueryKind::CostSummary
        | QueryKind::Attributes { .. }
        | QueryKind::Queries
        | QueryKind::Monomorphization => (target.clone(), String::new()),
        QueryKind::AffectedBy { .. } => unreachable!("affected-by returned via dedicated branch"),
        // Effects and Concurrency accept BOTH a per-function target
        // (`<file>.kara.<function>`) and a whole-program target (a bare
        // `<file>.kara` with no trailing `.function`). The latter — an
        // empty function key — emits every function's effects/parallel
        // bands plus the call graph, the Cartographer effect-graph
        // artifact. A target with a trailing function still splits as
        // before. Ownership takes a bare file the same way, listing every
        // function (B-2026-10-30-17).
        QueryKind::Effects | QueryKind::Concurrency | QueryKind::Ownership
            if target.ends_with(".kara") =>
        {
            (target.clone(), String::new())
        }
        _ => split_query_function_target(target),
    };
    Command::Query {
        kind,
        file,
        function,
    }
}

/// Split a per-function query target `<file>.<function>` into its file path
/// and function key.
///
/// A function key may itself contain a dot: impl methods are keyed
/// `Type.method` (mirroring `OwnershipChecker::check_function` /
/// `query_ownership`'s `param_modes` keys). A naive last-dot `rsplit_once('.')`
/// therefore mis-splits `foo.kara.Type.method` into file `foo.kara.Type` —
/// methods become unreachable. Since query targets are `.kara` source files,
/// split at the `.kara.` extension boundary instead, which keeps the whole
/// `Type.method` qualifier intact. Targets without the extension (legacy /
/// extensionless) fall back to the last-dot split.
fn split_query_function_target(target: &str) -> (String, String) {
    const EXT: &str = ".kara.";
    if let Some(idx) = target.find(EXT) {
        let file = target[..idx + ".kara".len()].to_string();
        let function = target[idx + EXT.len()..].to_string();
        if function.is_empty() {
            eprintln!("error: query target must be <file>.<function>, got '{target}'");
            process::exit(1);
        }
        return (file, function);
    }
    match target.rsplit_once('.') {
        Some((f, func)) if !func.is_empty() => (f.to_string(), func.to_string()),
        _ => {
            eprintln!("error: query target must be <file>.<function>, got '{target}'");
            process::exit(1);
        }
    }
}

/// Parse the `<target>` argument of `karac query affected-by` into
/// `(file_path, TargetSpec)`. Supported forms:
///   - `src/foo.kara`            → File
///   - `src/foo.kara:42`         → FileRange (single line)
///   - `src/foo.kara:42-58`      → FileRange (inclusive)
///   - `src/foo.kara:my_fn`      → Function (bare)
///   - `src/foo.kara:Type.method`→ Function (qualified)
///   - `C:\proj\foo.kara:my_fn`  → Function (Windows drive prefix)
fn parse_affected_by_target(raw: &str) -> (String, crate::call_graph::TargetSpec) {
    // The `:` separator divides a file path from an optional qualifier.
    // A Windows drive prefix (`C:\` / `C:/`) also contains a colon —
    // skip it before searching, or `C:\proj\x.kara:my_fn` splits into
    // file `C` (surfaced by windows CI: `error: cannot read 'C'`,
    // run 27050468497). The prefix shape is pinned to
    // `<ascii-alpha>:<slash>` so a relative unix path like `a:b`
    // keeps its existing first-colon split.
    let bytes = raw.as_bytes();
    let search_from = if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        2
    } else {
        0
    };
    let Some(colon) = raw[search_from..].find(':').map(|i| i + search_from) else {
        return (
            raw.to_string(),
            crate::call_graph::TargetSpec::File(raw.to_string()),
        );
    };
    let (file, rest) = raw.split_at(colon);
    let rest = &rest[1..]; // skip the `:`
    if rest.is_empty() {
        eprintln!("error: empty target qualifier after `:` in '{raw}'");
        process::exit(1);
    }
    // Numeric forms are line / line-range.
    let starts_with_digit = rest.chars().next().is_some_and(|c| c.is_ascii_digit());
    if starts_with_digit {
        if let Some((lo_str, hi_str)) = rest.split_once('-') {
            let lo: usize = lo_str.parse().unwrap_or_else(|_| {
                eprintln!("error: invalid line range start '{lo_str}' in '{raw}'");
                process::exit(1);
            });
            let hi: usize = hi_str.parse().unwrap_or_else(|_| {
                eprintln!("error: invalid line range end '{hi_str}' in '{raw}'");
                process::exit(1);
            });
            if lo > hi {
                eprintln!("error: line range start ({lo}) exceeds end ({hi}) in '{raw}'");
                process::exit(1);
            }
            return (
                file.to_string(),
                crate::call_graph::TargetSpec::FileRange(file.to_string(), lo, hi),
            );
        }
        let line: usize = rest.parse().unwrap_or_else(|_| {
            eprintln!("error: invalid line number '{rest}' in '{raw}'");
            process::exit(1);
        });
        return (
            file.to_string(),
            crate::call_graph::TargetSpec::FileRange(file.to_string(), line, line),
        );
    }
    // Otherwise treat the rest as a function key. `::`-joined paths
    // (multi-module convention) collapse to a `.`-joined key so the
    // resolver sees the canonical call-graph shape.
    let name = rest.replace("::", ".");
    (
        file.to_string(),
        crate::call_graph::TargetSpec::Function(name),
    )
}

/// Installs the `[link]` table of the manifest `path` is under, if it has
/// one that loads (a single file needs no manifest): the libraries an
/// `extern "C"` call is looked up in, by the MIR interpreter's `dlopen` and
/// the compiled backend's link line (B-2026-10-22-10).
pub(crate) fn install_manifest_link(path: &str) {
    let dir = std::path::Path::new(path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    if let Some(m) = crate::manifest::discover_project_root(dir)
        .and_then(|root| crate::manifest::load_from_root(&root).ok())
    {
        if !m.link_libs.is_empty() || !m.link_search_paths.is_empty() {
            crate::target::set_native_link_config(m.link_libs, m.link_search_paths);
        }
    }
}

/// Installs the `[link]` table of the manifest `m` for this process: what
/// [`install_manifest_link`] does for a command that has its manifest in
/// hand (`karac run`, `karac test`; B-2026-11-22-55).
pub(crate) fn install_link_table(m: &crate::manifest::Manifest) {
    if !m.link_libs.is_empty() || !m.link_search_paths.is_empty() {
        crate::target::set_native_link_config(m.link_libs.clone(), m.link_search_paths.clone());
    }
}

/// Hands the installed `[link]` table to a `karac_jit_runner` about to run a
/// compiled program, which opens the libraries before the JIT resolves the
/// program's `extern "C"` calls (unit-separator joined, as
/// `KARAC_PROGRAM_ARGS` is).
#[cfg(feature = "llvm")]
pub(crate) fn jit_link_env(cmd: &mut process::Command) {
    if let Some(link) = crate::target::native_link_config() {
        cmd.env("KARAC_JIT_LINK_LIBS", link.libs.join("\u{1F}"));
        cmd.env("KARAC_JIT_LINK_PATHS", link.search_paths.join("\u{1F}"));
        let origins: Vec<String> = link
            .origins
            .iter()
            .map(|(l, p)| format!("{l}={p}"))
            .collect();
        cmd.env("KARAC_JIT_LINK_ORIGINS", origins.join("\u{1F}"));
    }
}

/// The program's `Env.args()` under the hidden MIR runners: what the MIR
/// interpreter reports when nothing set them (`["main"]`), unless the caller
/// passed `KARAC_PROGRAM_ARGS` itself (B-2026-10-22-27).
#[cfg(feature = "llvm")]
fn program_args_env(cmd: &mut process::Command) {
    if std::env::var_os("KARAC_PROGRAM_ARGS").is_none() {
        cmd.env("KARAC_PROGRAM_ARGS", "main");
    }
}

/// `--legacy` named the pipeline M3 deleted (B-2026-10-22-12, -13, -14, -45).
fn legacy_removed() -> ! {
    eprintln!(
        "error: --legacy is gone: the legacy pipeline was removed at M3, and every command \
         runs on v2"
    );
    process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::classify_explain_name;
    use super::parse_affected_by_target;
    use super::split_query_function_target;
    use crate::call_graph::TargetSpec;

    /// Per-function query targets (`ownership` / `effects` / `concurrency`).
    /// The `Type.method` case is the regression: a last-dot split mis-routed
    /// `foo.kara.Type.method` to file `foo.kara.Type`, making impl methods
    /// unreachable (surfaced by the Tangle dogfooding project).
    #[test]
    fn query_function_target_split_matrix() {
        // Free function — split at the `.kara.` boundary.
        assert_eq!(
            split_query_function_target("src/foo.kara.my_fn"),
            ("src/foo.kara".to_string(), "my_fn".to_string())
        );
        // Impl method — the qualifier dot is preserved.
        assert_eq!(
            split_query_function_target("src/foo.kara.GraphNode.add_edge"),
            ("src/foo.kara".to_string(), "GraphNode.add_edge".to_string())
        );
        // Multi-segment directory path with its own dots stays intact.
        assert_eq!(
            split_query_function_target("a.b/foo.kara.Type.method"),
            ("a.b/foo.kara".to_string(), "Type.method".to_string())
        );
        // Extensionless target falls back to the last-dot split.
        assert_eq!(
            split_query_function_target("foo.my_fn"),
            ("foo".to_string(), "my_fn".to_string())
        );
    }

    /// Pure string parsing — the Windows drive-prefix cases run (and
    /// regress) on every host, not just windows CI.
    #[test]
    fn affected_by_target_parse_matrix() {
        // Unix forms (pre-existing behavior, unchanged).
        assert!(matches!(
            parse_affected_by_target("src/foo.kara").1,
            TargetSpec::File(f) if f == "src/foo.kara"
        ));
        assert!(matches!(
            parse_affected_by_target("src/foo.kara:42").1,
            TargetSpec::FileRange(f, 42, 42) if f == "src/foo.kara"
        ));
        assert!(matches!(
            parse_affected_by_target("src/foo.kara:42-58").1,
            TargetSpec::FileRange(f, 42, 58) if f == "src/foo.kara"
        ));
        assert!(matches!(
            parse_affected_by_target("src/foo.kara:my_fn").1,
            TargetSpec::Function(n) if n == "my_fn"
        ));
        // `::` module convention collapses to the `.` call-graph key.
        assert!(matches!(
            parse_affected_by_target("src/foo.kara:m::my_fn").1,
            TargetSpec::Function(n) if n == "m.my_fn"
        ));

        // Windows drive prefixes: the drive colon is not a separator.
        // (windows CI run 27050468497: `C:\...\x.kara:middle` parsed as
        // file `C`.)
        assert!(matches!(
            parse_affected_by_target(r"C:\proj\x.kara").1,
            TargetSpec::File(f) if f == r"C:\proj\x.kara"
        ));
        let (file, spec) = parse_affected_by_target(r"C:\proj\x.kara:middle");
        assert_eq!(file, r"C:\proj\x.kara");
        assert!(matches!(spec, TargetSpec::Function(n) if n == "middle"));
        assert!(matches!(
            parse_affected_by_target("c:/proj/x.kara:42").1,
            TargetSpec::FileRange(f, 42, 42) if f == "c:/proj/x.kara"
        ));
        assert!(matches!(
            parse_affected_by_target(r"D:\x.kara:10-20").1,
            TargetSpec::FileRange(f, 10, 20) if f == r"D:\x.kara"
        ));

        // A bare `x:y` (no slash after the colon) keeps the original
        // first-colon split — only the pinned `<alpha>:<slash>` shape
        // is treated as a drive prefix.
        assert!(matches!(
            parse_affected_by_target("a:b").1,
            TargetSpec::Function(n) if n == "b"
        ));
    }

    /// A bare `karac explain <NAME>` token must land in the taxonomy
    /// the token's own shape implies — this is what lets a caller
    /// paste `code` or `class` straight out of a
    /// `karac check --output=json` record.
    #[test]
    fn bare_explain_name_is_classified_by_shape() {
        use crate::cli::ExplainTarget as T;
        assert!(matches!(classify_explain_name("E0200"), T::Code(c) if c == "E0200"));
        assert!(matches!(classify_explain_name("W0244"), T::Code(c) if c == "W0244"));
        assert!(matches!(
            classify_explain_name("TYPE_MISMATCH"),
            T::Class(c) if c == "TYPE_MISMATCH"
        ));
        assert!(matches!(
            classify_explain_name("OWNERSHIP_BORROW_CONFLICT"),
            T::Class(_)
        ));
        assert!(matches!(classify_explain_name("closures"), T::Concept(c) if c == "closures"));
        // Not only `E` / `W`: the ownership notes are `N05xx` and the FFI
        // lint hint is `L0001`. While the arm accepted only the two error
        // prefixes these reached the CLASS lookup and came back as "unknown
        // diagnostic class 'N0503'" (B-2026-08-20-31).
        assert!(matches!(classify_explain_name("N0503"), T::Code(c) if c == "N0503"));
        assert!(matches!(classify_explain_name("L0001"), T::Code(c) if c == "L0001"));
        // A class name always has a non-digit after its first character, so
        // widening the code arm cannot swallow one.
        assert!(matches!(classify_explain_name("LINT_WARNING"), T::Class(_)));
        assert!(matches!(classify_explain_name("OTHER"), T::Class(_)));
    }

    /// A catalogued code typed in lower case is the code, not an unknown
    /// concept; a concept name is never taken for one (B-2026-11-07-47).
    #[test]
    fn lowercase_explain_code_is_the_code() {
        use crate::cli::ExplainTarget as T;
        assert!(matches!(classify_explain_name("e0500"), T::Code(c) if c == "E0500"));
        assert!(matches!(
            classify_explain_name("e_not_cross_task"),
            T::Code(c) if c == "E_NOT_CROSS_TASK"
        ));
        assert!(matches!(classify_explain_name("e9999"), T::Concept(_)));
        assert!(matches!(classify_explain_name("closures"), T::Concept(_)));
    }

    /// Shapes that are *nearly* a code must not be swallowed by the
    /// code arm — `E` alone has no digits, and `E02a0` is not numeric.
    /// Both fall through to the class arm (they are upper-case), where
    /// the renderer reports an unknown class rather than an unknown
    /// code. The point is that neither panics or silently resolves.
    #[test]
    fn near_code_shapes_do_not_masquerade_as_codes() {
        use crate::cli::ExplainTarget as T;
        assert!(matches!(classify_explain_name("E"), T::Class(_)));
        assert!(matches!(classify_explain_name("E02A0"), T::Class(_)));
        // A catalogued code in lower case is the code (B-2026-11-07-47).
        assert!(matches!(classify_explain_name("e0200"), T::Code(c) if c == "E0200"));
        assert!(matches!(classify_explain_name("e02a0"), T::Concept(_)));
    }
}
