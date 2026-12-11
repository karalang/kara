//! `karac fmt` / `debug` / `fix` / `migrate` — the source-rewriting tools.
//!
//! Extracted verbatim from `cli.rs` (structural-debt extraction, slice 1).
//! Free functions are `pub(super)` — private plumbing of the CLI module.

use super::*;

/// `karac fmt [--check] [--write] [<path>...]`. With no path, every `.kara`
/// file under the package's `src/` (the package around the working
/// directory) is formatted in place; a directory is walked the same way. A
/// lone file prints its formatted text to stdout unless `--write` is given.
/// `--check` writes nothing, lists each file that would change and exits 1
/// if any would. A file that does not parse is reported and the rest are
/// still formatted; the exit is then 1 (B-2026-10-30-30).
pub(super) fn cmd_fmt(paths: &[String], check: bool, write: bool) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    if let [file] = paths {
        if !check && !write && !std::path::Path::new(file).is_dir() {
            match format_file(file) {
                Some((_, formatted)) => print!("{formatted}"),
                None => process::exit(1),
            }
            return;
        }
    }
    let mut files = Vec::new();
    if paths.is_empty() {
        let Some(root) = crate::manifest::discover_project_root(&cwd) else {
            eprintln!(
                "error[E0227]: `karac fmt` with no path formats the package around the working \
                 directory, and there is no `kara.toml` here or above it; name a file or \
                 directory: `karac fmt <path>`"
            );
            process::exit(1);
        };
        files = kara_files_under(&root.join("src"));
        if files.is_empty() {
            eprintln!(
                "error: no `.kara` files under {}",
                root.join("src").display()
            );
            process::exit(1);
        }
    } else {
        for path in paths {
            let p = std::path::Path::new(path);
            if p.is_dir() {
                files.extend(kara_files_under(p));
            } else {
                files.push(p.to_path_buf());
            }
        }
    }
    let mut failed = false;
    let mut changed = false;
    for path in files {
        let shown = path.strip_prefix(&cwd).unwrap_or(&path).to_string_lossy();
        let Some((source, formatted)) = format_file(&shown) else {
            failed = true;
            continue;
        };
        if formatted == source {
            continue;
        }
        changed = true;
        if check {
            println!("{shown}");
        } else if let Err(e) = std::fs::write(&path, &formatted) {
            eprintln!("error: cannot write '{shown}': {e}");
            failed = true;
        }
    }
    if failed || (check && changed) {
        process::exit(1);
    }
}

/// The file's source and its formatted text, or `None` after reporting
/// why it could not be read or parsed.
fn format_file(filename: &str) -> Option<(String, String)> {
    let source = match std::fs::read_to_string(filename) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: cannot read '{filename}': {e}");
            return None;
        }
    };
    let parsed = crate::parse(&source);
    if !parsed.errors.is_empty() {
        for err in &parsed.errors {
            eprintln!(
                "error[{}]: {}:{}:{}: {}",
                err.kind.code(),
                filename,
                err.span.line,
                err.span.column,
                err.message
            );
        }
        return None;
    }
    let formatted = crate::formatter::format_program_with_comments(&parsed.program, &source);
    Some((source, formatted))
}

/// Every `.kara` file under `dir`, in path order.
fn kara_files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "kara") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// `karac debug <crash.json>` — render a `std.panic` crash report
/// (`docs/design.md § 4. Crash Report Format`). `input` is a file path or `-`
/// for stdin. Default output is the human-readable form (TTY-aware colour);
/// `--output=json` re-emits the parsed structured JSON, pretty-printed — a
/// faithful, additive-safe passthrough that also validates the file is
/// well-formed JSON. Track 6 § CLI surface.
pub(super) fn cmd_debug(input: &str, output: OutputMode) {
    use std::io::Read as _;

    let raw = if input == "-" {
        let mut buf = String::new();
        if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
            eprintln!("error: reading crash report from stdin: {e}");
            process::exit(1);
        }
        buf
    } else {
        match std::fs::read_to_string(input) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error: reading crash report '{input}': {e}");
                process::exit(1);
            }
        }
    };

    let value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: '{input}' is not valid JSON: {e}");
            process::exit(1);
        }
    };

    match output {
        // Structured re-emit: pretty-print the parsed JSON verbatim. Preserves
        // any additive fields this `karac` doesn't model, and normalises
        // formatting for downstream tooling / diffing.
        OutputMode::Json | OutputMode::Jsonl => match serde_json::to_string_pretty(&value) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("error: re-serializing crash report: {e}");
                process::exit(1);
            }
        },
        OutputMode::Text => match crate::crash_report::CrashReport::from_value(&value) {
            Ok(report) => {
                print!(
                    "{}",
                    crate::crash_report::render(&report, crate::effect_render::ColorChoice::Auto)
                );
            }
            Err(e) => {
                eprintln!("error: '{input}' is not a crash report: {e}");
                process::exit(1);
            }
        },
    }
}

/// Apply machine-applicable suggestions back into the source file.
///
/// Runs the full single-file pipeline (resolve → typecheck → lower →
/// effectcheck → ownership → ...), then collects every diagnostic that
/// carries a `replacement: Some(_)` payload across all phases that have
/// gained machine-applicable metadata. Edits are sorted in reverse
/// byte-offset order (so earlier edits don't invalidate later offsets)
/// and the source file is overwritten. With `dry_run = true`, prints the
/// would-be rewrites to stdout without touching disk.
///
/// Phases that contribute fixes today:
/// - Resolver: E0112 (UnknownModule, round 12.29), E0113
///   (UnknownItemInModule, round 12.28), E0100 (UndefinedName) and E0104
///   (UndefinedType) — both pre-12-era. All four are `did you mean`
///   corrections; the suggestion is a concrete identifier and the error
///   span is the misspelled token.
/// - Ownership: N0507 (UnusedMutCaptureNote, round 12.31) — closure
///   prefix `mut ref` → `ref`. Note (not error), so it does not block
///   compilation; `karac fix` applies it opportunistically.
///
/// Other diagnostic kinds carry descriptive (multi-step) suggestions
/// that are not mechanically applicable; they remain visible through
/// `karac check` and must be acted on by hand.
/// `karac fix` with no file: every `.kara` file under the package's `src/`,
/// tests included, in path order, each fixed from the package's view of it
/// as `karac fix <file>` does (B-2026-10-30-28). A fix in one module is on
/// disk before the next module is checked.
/// Set while `karac fix` with no file walks the package.
static FIXING_PACKAGE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The one manifest edit `karac fix` makes: a `karac-toolchain.toml` whose
/// `version` is a bare number gets its quotes, in the pin file found from
/// `start` upward, the one `karac check` reads from there. A manifest is
/// project source, and this edit is determined; any other pin error stays
/// with `karac check` (review-thread ruling 2026-11-23, B-2026-11-23-2).
fn fix_toolchain_pin(start: &std::path::Path, dry_run: bool) {
    let Err(err) = crate::karac_toolchain::load_from_start(start) else {
        return;
    };
    let Some((path, offset, length, quoted)) = crate::karac_toolchain::version_quote_fix(&err)
    else {
        return;
    };
    let Ok(source) = std::fs::read_to_string(&path) else {
        return;
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let shown = path.strip_prefix(&cwd).unwrap_or(&path).display();
    if dry_run {
        let (line, col) = crate::byte_offset_to_line_col(&source, offset);
        println!("would apply 1 fix(es) to {shown}:");
        println!(
            "  {shown}:{line}:{col}: `{}` → `{quoted}`",
            &source[offset..offset + length]
        );
        return;
    }
    let mut rewritten = source;
    rewritten.replace_range(offset..offset + length, &quoted);
    match std::fs::write(&path, rewritten) {
        Ok(()) => println!("applied 1 fix(es) to {shown}"),
        Err(e) => eprintln!("error: cannot write {shown}: {e}"),
    }
}

pub(super) fn cmd_fix_project(dry_run: bool, lints: &crate::lints::CliLintOverrides) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let Some(root) = crate::manifest::discover_project_root(&cwd) else {
        eprintln!(
            "error[E0227]: `karac fix` with no file fixes the package around the working \
             directory, and there is no `kara.toml` here or above it; name a file: \
             `karac fix <file.kara>`"
        );
        process::exit(1);
    };
    fix_toolchain_pin(&root, dry_run);
    let files = kara_files_under(&root.join("src"));
    if files.is_empty() {
        eprintln!(
            "error: no `.kara` files under {}",
            root.join("src").display()
        );
        process::exit(1);
    }
    FIXING_PACKAGE.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut moved = false;
    for path in &files {
        let shown = path.strip_prefix(&cwd).unwrap_or(path);
        moved |= move_test_module(&shown.to_string_lossy(), dry_run).is_some();
    }
    move_opaque_structs(&files, dry_run);
    move_link_attributes(&root, &files, dry_run);
    // A moved test module is a new `_test.kara` file to fix.
    let files = if moved && !dry_run {
        kara_files_under(&root.join("src"))
    } else {
        files
    };
    // A fix in one file can uncover one in another that was visited first
    // (a module's import fixed, its users' calls then typed), so the files
    // are visited again while a round changes any of them (B-2026-11-27-93).
    let read_all = |files: &[std::path::PathBuf]| -> Vec<Option<String>> {
        files
            .iter()
            .map(|p| std::fs::read_to_string(p).ok())
            .collect()
    };
    let mut stuck = false;
    for round in 0..PACKAGE_FIX_ROUNDS {
        let before = read_all(&files);
        stuck = false;
        for path in &files {
            // Shown as the user would name it: relative to the working
            // directory when the package is under it.
            let shown = path.strip_prefix(&cwd).unwrap_or(path);
            stuck |= !fix_file(&shown.to_string_lossy(), dry_run, lints);
        }
        if dry_run || read_all(&files) == before || round + 1 == PACKAGE_FIX_ROUNDS {
            break;
        }
    }
    if stuck {
        process::exit(1);
    }
}

/// How many passes `karac fix` runs at most: a fix often uncovers the next
/// diagnostic (`s = s + i` becomes `s += i`, and only then is the loop a
/// fold), and one invocation runs until a pass applies nothing
/// (B-2026-11-15-131). The cap stops two fixes that undo each other.
const FIX_PASSES: usize = 10;

/// How many times a package-wide `karac fix` visits every file at most.
const PACKAGE_FIX_ROUNDS: usize = 4;

/// `karac fix <file>`. It fails when the file still has an error once
/// every fix is in, so a fix loop can tell a clean file from one only a
/// person can finish (B-2026-11-16-287).
pub(super) fn cmd_fix(filename: &str, dry_run: bool, lints: &crate::lints::CliLintOverrides) {
    // The pin `karac check <file>` reads: from the file's directory up.
    let file_dir = std::path::Path::new(filename)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    fix_toolchain_pin(file_dir, dry_run);
    let tests = move_test_module(filename, dry_run);
    let mut clean = fix_file(filename, dry_run, lints);
    if let Some(tests) = tests.filter(|_| !dry_run) {
        clean &= fix_file(&tests, dry_run, lints);
    }
    if !clean {
        process::exit(1);
    }
}

/// Moves the file's Rust `#[cfg(test)] mod tests { .. }` into its
/// `_test.kara` sibling (B-2026-11-27-92), and names the sibling. A dry run
/// only says it would.
fn move_test_module(filename: &str, dry_run: bool) -> Option<String> {
    let stem = filename.strip_suffix(".kara")?;
    if stem.ends_with("_test") {
        return None;
    }
    let source = std::fs::read_to_string(filename).ok()?;
    let moved = super::fix_test_module::split_rust_test_module(&source)?;
    let sibling = format!("{stem}_test.kara");
    if dry_run {
        println!("would move the test module of {filename} to {sibling}");
        return Some(sibling);
    }
    let tests = match std::fs::read_to_string(&sibling) {
        Ok(old) if !old.trim().is_empty() => format!("{}\n\n{}", old.trim_end(), moved.tests),
        _ => moved.tests,
    };
    if let Err(e) = std::fs::write(&sibling, tests) {
        eprintln!("error: could not write {sibling}: {e}");
        return None;
    }
    if let Err(e) = std::fs::write(filename, moved.source) {
        eprintln!("error: could not write {filename}: {e}");
        return None;
    }
    println!(
        "moved the test module of {} to {}",
        filename.replace('\\', "/"),
        sibling.replace('\\', "/")
    );
    Some(sibling)
}

/// Turns each Rust zero-sized `#[repr(C)]` struct, the stand-in for an
/// opaque C type, into an opaque type in its file's `unsafe extern` block,
/// with its uses in every file of the package taking the Kāra name
/// (design.md § Opaque foreign types, CN-8). A dry run only says it would.
fn move_opaque_structs(files: &[std::path::PathBuf], dry_run: bool) {
    let mut names: Vec<(String, String)> = Vec::new();
    let mut moved: Vec<(&std::path::PathBuf, String)> = Vec::new();
    for path in files {
        let Ok(source) = std::fs::read_to_string(path) else {
            continue;
        };
        if let Some((rest, found)) = super::fix_link_attr::split_opaque_structs(&source) {
            names.extend(found);
            moved.push((path, rest));
        }
    }
    if names.is_empty() {
        return;
    }
    let shown: Vec<&str> = names.iter().map(|(c, _)| c.as_str()).collect();
    let shown = shown.join(", ");
    if dry_run {
        println!("would declare the opaque C types {shown} in their extern blocks");
        return;
    }
    for path in files {
        if moved.iter().any(|(p, _)| *p == path) {
            continue;
        }
        let Ok(source) = std::fs::read_to_string(path) else {
            continue;
        };
        if let Some(text) = super::fix_link_attr::rename_opaque_uses(&source, &names) {
            if let Err(e) = std::fs::write(path, text) {
                eprintln!("error: could not write {}: {e}", path.display());
                return;
            }
        }
    }
    for (path, rest) in moved {
        if let Err(e) = std::fs::write(path, rest) {
            eprintln!("error: could not write {}: {e}", path.display());
            return;
        }
    }
    println!("declared the opaque C types {shown} in their extern blocks");
}

/// Moves each Rust `#[link(name = "..")]` on an `extern` block into the
/// package's `kara.toml` `[link] libs` (design.md § Linking foreign
/// libraries). A dry run only says it would.
fn move_link_attributes(root: &std::path::Path, files: &[std::path::PathBuf], dry_run: bool) {
    let manifest_path = root.join("kara.toml");
    let Ok(manifest) = std::fs::read_to_string(&manifest_path) else {
        return;
    };
    let mut libs: Vec<String> = Vec::new();
    let mut moved: Vec<(&std::path::PathBuf, String)> = Vec::new();
    for path in files {
        let Ok(source) = std::fs::read_to_string(path) else {
            continue;
        };
        if let Some((rest, named)) = super::fix_link_attr::split_link_attributes(&source) {
            for l in named {
                if !libs.contains(&l) {
                    libs.push(l);
                }
            }
            moved.push((path, rest));
        }
    }
    if moved.is_empty() {
        return;
    }
    let shown = libs.join(", ");
    if dry_run {
        println!("would move `#[link]` ({shown}) into kara.toml's [link] libs");
        return;
    }
    if let Some(updated) = super::fix_link_attr::add_link_libs(&manifest, &libs) {
        if let Err(e) = std::fs::write(&manifest_path, updated) {
            eprintln!("error: could not write {}: {e}", manifest_path.display());
            return;
        }
    }
    for (path, rest) in moved {
        if let Err(e) = std::fs::write(path, rest) {
            eprintln!("error: could not write {}: {e}", path.display());
            return;
        }
    }
    println!("moved `#[link]` ({shown}) into kara.toml's [link] libs");
}

/// [`fix_file`] with the CLI's default lint levels.
pub(super) fn fix_file_for_parity(filename: &str) -> bool {
    fix_file(filename, false, &crate::lints::CliLintOverrides::default())
}

/// [`cmd_fix`]'s work: whether the file checks without an error afterwards.
/// A dry run writes nothing, so it reports only what it would apply.
fn fix_file(filename: &str, dry_run: bool, lints: &crate::lints::CliLintOverrides) -> bool {
    // A migration (`KARAC_*_MIGRATE`) is one reviewable rewrite: one pass.
    let migrating = [
        "KARAC_D5_MIGRATE",
        "KARAC_MARKER_MIGRATE",
        "KARAC_DEREF_MIGRATE",
    ]
    .iter()
    .any(|v| std::env::var_os(v).is_some());
    // `KARAC_FIX_PASSES=1` keeps the one-pass behaviour, for a test that
    // reads the diagnostics between passes.
    let passes = if dry_run || migrating {
        1
    } else {
        std::env::var("KARAC_FIX_PASSES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(FIX_PASSES)
            .max(1)
    };
    let total = run_passes(passes, |first| {
        (
            fix_pass(filename, dry_run, first, lints),
            read_source(filename),
        )
    });
    if total > 0 && !dry_run {
        println!("applied {total} fix(es) to {filename}");
    }
    if dry_run || migrating {
        return true;
    }
    let left = crate::check_source_at(&read_source(filename), std::path::Path::new(filename))
        .iter()
        .filter(|d| d.severity == "error")
        .count();
    if left > 0 {
        eprintln!(
            "error: {left} error(s) in {filename} have no machine-applicable fix; `karac check {filename}` lists them"
        );
    }
    left == 0
}

/// What one pass of `karac fix` finds in a file's text, before anything is
/// applied. The CLI and the editor's `source.fixAll` action both start here
/// (B-2026-12-03-97), so the two apply the same fixes.
enum PassPlan {
    /// The text does not parse and the parser offers no recovery edit: the
    /// parse errors, each a line to report.
    Unparseable(Vec<String>),
    /// The fixes to apply, deduplicated, in descending offset order, with
    /// the offsets of the edits left out because they lie past the end.
    Edits {
        edits: Vec<(usize, crate::resolver::TextEdit)>,
        before: ParseCount,
        outside: Vec<usize>,
    },
}

/// The fixes one pass of `karac fix` applies to `source`, the text of
/// `filename`. It writes nothing and prints nothing.
fn plan_pass(filename: &str, source: &str, lints: &crate::lints::CliLintOverrides) -> PassPlan {
    // The lint levels `karac check` has with the same flags: `fix` applies
    // the machine-applicable fixes of exactly the diagnostics `check
    // --output=json` reports. The style lints are off in both unless a
    // `-W NAME`, `#[warn(NAME)]` or `[lints]` entry turns them on
    // (B-2026-11-20-68, which reverses B-2026-11-05-31's `fix`-only default).
    let mut pipeline = Pipeline::new(filename, source)
        .with_lint_overrides(lints.clone())
        .strict_core()
        .with_library();
    // Each edit carries the id of the fix it belongs to: a multi-edit
    // envelope is one fix, applied or skipped whole.
    let mut fixes = FixSet::default();
    if pipeline.has_parse_errors() {
        // The file doesn't fully parse, but parsing may still have
        // synthesized machine-applicable recovery edits (e.g. deleting a
        // stray comma in a comma-separated `with` clause). Apply those —
        // each pass unblocks the next re-check. Post-parse phases can't run
        // on an unparseable file, so only parse edits are available here; if
        // there are none, report the parse errors and exit as before.
        fixes.singles(pipeline.parsed.fix_edits.values().cloned());
        // Multi-edit parse envelopes (B-2026-08-13-13) — the brace-wrap for a
        // bare assignment `match` arm body. Both halves or neither, so they
        // live only here, never in the single-edit map.
        fixes.groups(pipeline.parsed.fix_diffs.values());
        complement_integer_bangs(filename, source, &mut fixes);
        if fixes.edits.is_empty() {
            return PassPlan::Unparseable(
                pipeline
                    .parsed
                    .errors
                    .iter()
                    .map(|err| {
                        format!(
                            "error[{}]: {}:{}:{}: {}",
                            err.kind.code(),
                            filename,
                            err.span.line,
                            err.span.column,
                            err.message
                        )
                    })
                    .collect(),
            );
        }
    } else if let Some(member) = package_member_fixes(filename, source, lints) {
        // A module of a package is fixed from the package's view of it,
        // as `karac check` and `karac run` read it (B-2026-10-25-26).
        fixes = member;
    } else {
        // A module checked alone, while another file of its package does
        // not parse yet, is still held to its package's `public_effects`:
        // under "inferred" no public function owes a clause, and the one a
        // lone file's partial view would write is wrong (example:litesql).
        if let Some(mf) = super::run_check_cmds::package_root_of_member(filename)
            .and_then(|root| manifest::load_from_root(&root).ok())
        {
            pipeline.profile_config.public_effects = mf.profile_config.public_effects;
        }
        pipeline.run_all_checks();
        collect_fixes(&pipeline, source, &mut fixes);
    }

    // D5 migration (`docs/core-semantics.md` §4.1): with `KARAC_D5_MIGRATE`
    // set, `karac fix` writes `own` on every bare parameter and receiver whose
    // body needs ownership, and nothing else, so the migration is one
    // reviewable rewrite. `own T` means `T` until the flip.
    // `KARAC_D5_MIGRATE=all` writes it on every bare non-`Copy` position, for
    // placeholder bodies that say nothing about what the real code keeps.
    if std::env::var_os("KARAC_D5_MIGRATE").is_some() {
        fixes = FixSet::default();
        let keep_meaning = std::env::var("KARAC_D5_MIGRATE").is_ok_and(|v| v == "all");
        // `all` reads only signatures, so a baked stdlib file (which the
        // resolver refuses outside the compiler) needs no type check: a
        // type it cannot see is taken as not `Copy`, and gets `own`.
        let untyped = crate::typechecker::TypeCheckResult::default();
        let typed = pipeline.typed.as_ref().or(keep_meaning.then_some(&untyped));
        if let (false, Some(t)) = (pipeline.has_parse_errors(), typed) {
            let _core_rules = crate::ownership::CoreRulesGuard::new(true);
            // Derive-synthesized methods carry spans that are not this
            // file's text, so an insertion lands only where the source shows
            // a parameter's type (after its `:`) or a `self` receiver.
            let at_param = |offset: usize| {
                let (Some(before), Some(after)) = (source.get(..offset), source.get(offset..))
                else {
                    return false;
                };
                before.trim_end().ends_with(':')
                    || (after.starts_with("self")
                        && !after[4..].starts_with(|c: char| c.is_alphanumeric() || c == '_'))
            };
            fixes.singles(
                crate::ownership::d5_own_param_edits(&pipeline.parsed.program, t, keep_meaning)
                    .into_iter()
                    .filter(|e| at_param(e.offset)),
            );
        }
    }

    // Call-site marker migration (design.md § Call-site `mut` markers,
    // B-2026-10-14-25): with `KARAC_MARKER_MIGRATE` set, `karac fix` writes
    // only the `mut` markers the v1 rule adds, so the rewrite is one
    // reviewable change.
    if std::env::var_os("KARAC_MARKER_MIGRATE").is_some() {
        fixes
            .edits
            .retain(|(_, e)| e.length == 0 && e.replacement == "mut ");
    }

    // Plain `=` through a `mut ref` migration (design.md § Auto-deref,
    // B-2026-10-19-16): with `KARAC_DEREF_MIGRATE` set, `karac fix` writes
    // only the `*` the rule inserts, so the rewrite is one reviewable change.
    if std::env::var_os("KARAC_DEREF_MIGRATE").is_some() {
        fixes
            .edits
            .retain(|(_, e)| e.length == 0 && e.replacement == "*");
    }

    let mut outside = Vec::new();
    let mut edits = dedupe_fixes(fixes.edits);
    // An edit that points past the end of this file belongs to no text here;
    // it is skipped, and the file's other edits still apply (B-2026-10-19-17).
    edits.retain(|(_, e)| {
        let inside = e
            .offset
            .checked_add(e.length)
            .is_some_and(|end| end <= source.len());
        if !inside {
            outside.push(e.offset);
        }
        inside
    });
    PassPlan::Edits {
        edits,
        before: ParseCount::of(&pipeline.parsed),
        outside,
    }
}

/// [`rewrite_pass`]'s result: the new text, how many edits it applied, and
/// the edits it left out because each alone would not parse.
struct PassRewrite<'e> {
    text: String,
    applied: usize,
    skipped: Vec<&'e crate::resolver::TextEdit>,
}

/// Why [`rewrite_pass`] wrote nothing.
enum PassRefusal {
    /// An edit lies past the end of the text.
    PastEnd,
    /// The edits, even with the ones that break the parse alone left out,
    /// parse worse than the text did.
    ParsesWorse,
}

/// `source` with a pass's `edits` applied, as `karac fix` writes it and the
/// editor's `source.fixAll` action offers it.
///
/// It refuses a rewrite that PARSES WORSE than the input.
///
/// Every machine-applicable edit is an (offset, length, replacement)
/// triple, and nothing downstream checks that the offset still means what
/// the diagnostic meant. B-2026-08-11-35 is what that costs: an edit whose
/// span had not been rebased out of an f-string hole landed ~77 bytes early
/// and deleted everything in between, truncating mid-token — and `fix`
/// reported `applied 1 fix(es)` and exited 0, over a file with no backup.
/// The bounds check did not catch it, because the bogus range was
/// comfortably inside the file.
///
/// A corrupting edit essentially always breaks the parse, so re-parsing the
/// result is a cheap, general net across every fix producer rather than a
/// guard bolted onto the one that misfired — including producers that do not
/// exist yet. The test is "no WORSE", not "clean": [`plan_pass`]
/// deliberately offers recovery edits for a file that does not parse, and
/// each pass is meant to reduce the count, not necessarily reach zero in one
/// go.
///
/// One bad fix must not cost the good ones in the same pass, so when the
/// whole set parses worse, each fix (a multi-edit envelope as a unit) is
/// tried alone and the ones that break the parse by themselves are left
/// out. The rest are applied only if they, together, still parse no worse.
///
/// Last, a fix that removed a library name's last use takes its import too:
/// no diagnostic flags that import, so this step is the only place it goes.
fn rewrite_pass<'e>(
    source: &str,
    before: ParseCount,
    edits: &'e [(usize, crate::resolver::TextEdit)],
) -> Result<PassRewrite<'e>, PassRefusal> {
    let mut rewritten =
        apply_edits(source, edits.iter().map(|(_, e)| e)).ok_or(PassRefusal::PastEnd)?;
    let mut applied = edits.len();
    let mut skipped = Vec::new();
    if before.worse(&rewritten) {
        let (r, kept, left_out) =
            drop_unparseable_fixes(source, before, edits).ok_or(PassRefusal::ParsesWorse)?;
        rewritten = r;
        applied = kept;
        skipped = left_out;
    }
    Ok(PassRewrite {
        text: crate::library_imports::drop_imports_left_unused(source, &rewritten),
        applied,
        skipped,
    })
}

/// `karac fix`'s passes over one file. `pass` runs one, given whether it is
/// the first, and returns how many fixes it applied and the text after it.
/// The passes stop when one applies nothing, when the text comes back to one
/// seen before (two fixes that undo each other), or after `passes`.
fn run_passes(passes: usize, mut pass: impl FnMut(bool) -> (usize, String)) -> usize {
    let mut total = 0;
    let mut seen = std::collections::HashSet::new();
    for n in 0..passes {
        let (applied, text) = pass(n == 0);
        total += applied;
        if applied == 0 || !seen.insert(text) {
            break;
        }
    }
    total
}

/// The text `karac fix` would leave `source` as, the text of `filename`,
/// computed in memory: every pass's fixes applied, with nothing written. The
/// editor's `source.fixAll` action offers this (B-2026-12-03-97), so the
/// editor and the CLI apply fixes along one path. A module of a package is
/// fixed from the package's view, which is read from the saved files, as
/// `karac fix` reads it.
pub(crate) fn fix_text(
    filename: &str,
    source: &str,
    lints: &crate::lints::CliLintOverrides,
) -> String {
    let mut text = source.to_string();
    run_passes(FIX_PASSES, |_| {
        let applied = match plan_pass(filename, &text, lints) {
            PassPlan::Edits { edits, before, .. } if !edits.is_empty() => {
                match rewrite_pass(&text, before, &edits) {
                    Ok(r) => {
                        let n = r.applied;
                        text = r.text;
                        n
                    }
                    Err(_) => 0,
                }
            }
            _ => 0,
        };
        (applied, text.clone())
    });
    text
}

/// One pass of `karac fix` over `filename`: the number of fixes it wrote.
/// Only the first pass reports a file with nothing to fix, or exits on one it
/// cannot fix; a later pass returns 0 and leaves the earlier passes' work.
fn fix_pass(
    filename: &str,
    dry_run: bool,
    first: bool,
    lints: &crate::lints::CliLintOverrides,
) -> usize {
    let source = read_source(filename);
    let (deduped, before) = match plan_pass(filename, &source, lints) {
        PassPlan::Unparseable(_) if !first => return 0,
        PassPlan::Unparseable(errors) => {
            for line in errors {
                eprintln!("{line}");
            }
            process::exit(1);
        }
        PassPlan::Edits {
            edits,
            before,
            outside,
        } => {
            for offset in outside {
                eprintln!("warning: skipping a fix at byte {offset} that lies outside {filename}");
            }
            (edits, before)
        }
    };
    if deduped.is_empty() {
        if first {
            println!("(no fixable diagnostics in {filename})");
        }
        return 0;
    }

    if dry_run {
        println!("would apply {} fix(es) to {filename}:", deduped.len());
        for (_, edit) in deduped.iter().rev() {
            // Render in source order for human readability.
            let original = source
                .get(edit.offset..edit.offset.saturating_add(edit.length))
                .unwrap_or("<?>");
            let (line, col) = crate::byte_offset_to_line_col(&source, edit.offset);
            println!(
                "  {filename}:{line}:{col}: `{}` → `{}`",
                original, edit.replacement
            );
        }
        return deduped.len();
    }

    let rewrite = match rewrite_pass(&source, before, &deduped) {
        Ok(r) => r,
        Err(PassRefusal::PastEnd) => {
            // Source shrank between read and apply — bail rather than produce
            // an out-of-bounds slice.
            eprintln!(
                "error: fix would write past end of file — aborting without modifying {filename}"
            );
            process::exit(1);
        }
        Err(PassRefusal::ParsesWorse) if !first => return 0,
        Err(PassRefusal::ParsesWorse) => {
            eprintln!(
                "error: applying {} fix(es) would leave {filename} with MORE parse errors \
                 than it started with — refusing to write.\n       \
                 This means a fix's edit range did not mean what its diagnostic meant; the \
                 file is unchanged. Re-run with `--dry-run` to see the edits, and please \
                 report it.",
                deduped.len()
            );
            process::exit(1);
        }
    };
    for edit in &rewrite.skipped {
        let (line, col) = crate::byte_offset_to_line_col(&source, edit.offset);
        eprintln!(
            "warning: skipped a fix at {filename}:{line}:{col} (`{}`): applying it \
             would not parse; please report it",
            edit.replacement
        );
    }
    if let Err(e) = std::fs::write(filename, &rewrite.text) {
        eprintln!("error: failed to write {filename}: {e}");
        process::exit(1);
    }
    rewrite.applied
}

/// The machine-applicable edits every phase of a checked `pipeline` offers,
/// as offsets into `source`, the text it checked.
fn collect_fixes(pipeline: &Pipeline, source: &str, fixes: &mut FixSet) {
    if let Some(ref r) = pipeline.resolved {
        fixes.anchored(
            r.errors
                .iter()
                .filter_map(|e| Some((e.span.offset, e.replacement.as_deref().cloned()?))),
        );
        // Multi-edit envelopes (B-2026-07-31-33). A rename that has to
        // touch use sites as well as the declaration cannot fit the
        // single-edit `replacement` slot, so it lands here instead —
        // and only here, so applying just `replacement` can never leave
        // a half-renamed program behind.
        fixes.anchored_groups(&r.error_fix_diffs);
    }
    if let Some(ref ef) = pipeline.effects {
        fixes.anchored(
            ef.errors
                .iter()
                .filter_map(|e| Some((e.span.offset, e.replacement.as_deref().cloned()?))),
        );
    }
    // A typecheck fix-it that inserts after an expression comes first at its
    // spot: an ownership edit inserting there answers a move the type error
    // itself caused (`let kept: Str = digits;` read as a move of `digits`,
    // whose `.clone()` would leave a view of a temporary, kata 2117).
    let typed_inserts: std::collections::HashSet<usize> = pipeline
        .typed
        .iter()
        .flat_map(|t| t.errors.iter())
        .filter_map(|e| e.fix_it.as_ref())
        .filter(|f| f.span.length == 0)
        .map(|f| f.span.offset)
        .collect();
    // A typecheck error with a fix at the very spot an ownership error
    // answers is the same move seen twice, and their remedies do not compose
    // (`ref ` before it and `.clone()` after it, B-2026-11-15-132): the
    // typechecker's is kept, since it knows the place is borrowed.
    let typed_anchors: std::collections::HashSet<usize> = pipeline
        .typed
        .iter()
        .flat_map(|t| t.errors.iter())
        .filter(|e| e.fix_it.is_some())
        .map(|e| e.span.offset)
        .collect();
    if let Some(ref o) = pipeline.ownership {
        fixes.anchored(o.errors.iter().filter_map(|e| {
            let edit = e.replacement.as_deref().cloned()?;
            let answered = edit.length == 0
                && edit.replacement == "ref "
                && edit.offset == e.span.offset
                && typed_anchors.contains(&e.span.offset);
            (!answered && (edit.length != 0 || !typed_inserts.contains(&edit.offset)))
                .then_some((e.span.offset, edit))
        }));
        fixes.anchored(
            o.notes
                .iter()
                .filter_map(|e| Some((e.span.offset, e.replacement.as_deref().cloned()?))),
        );
        // Multi-edit `fix_diff` envelopes (B-2026-07-06-4). The
        // `ConcurrentSharedStruct` / `ConcurrentPlainStruct`
        // diagnostics carry a full machine-applicable migration
        // (`sync struct` keyword insert + per-mut-field `Mutex[T]`
        // wraps) in `error_fix_diffs`, keyed by the diagnostic's
        // primary span. `collect_diagnostics` already emits these as
        // a top-level `"fix_diff":[...]` array to JSON, but until now
        // `cmd_fix` collected only each error's single-edit
        // `.replacement` — so `karac fix` applied nothing for these
        // two even though the JSON advertised a fix. Flatten every
        // envelope's edits in here; the descending-offset sort +
        // overlap dedup below applies them safely alongside the
        // single-edit replacements.
        fixes.anchored_groups(&o.error_fix_diffs);
    }
    if let Some(ref t) = pipeline.typed {
        // Typecheck fix-its (e.g. E0205 missing-match-arm insertion, the
        // `#[non_exhaustive]` cross-package wildcard) use FixIt{span,
        // replacement}; convert to the TextEdit offset/length form.
        fixes.anchored(t.errors.iter().filter_map(|e| {
            e.fix_it.as_ref().map(|f| {
                let mut edit = crate::resolver::TextEdit {
                    offset: f.span.offset,
                    length: f.span.length,
                    replacement: f.replacement.clone(),
                };
                absorb_separator_before_semicolon(source, &mut edit);
                (e.span.offset, edit)
            })
        }));
        fixes.anchored_groups(&t.error_fix_diffs);
        // WARNINGS carry fix-its too, and until B-2026-08-03-9's
        // `map_value_clone_reinsert` there was no producer, so this channel
        // went unread — a warning could advertise a machine-applicable fix
        // in `--output=json` that `karac fix` then declined to apply. A
        // warning's fix is by definition optional-but-safe (the code
        // already compiles and is correct), which is exactly what `fix` is
        // for.
        //
        // `redundant_clone` is the exception that needs the code to compile:
        // it reads a bare parameter as a borrow, and an error's fix in this
        // same pass may write `own` on that parameter, so its fix waits for
        // a pass with no error (B-2026-11-14-3). `redundant_cast` and
        // `lossless_cast` wait the same way: they judge a cast under the
        // typing the errors left, and an error's fix in this pass may retype
        // the operand (`0` -> `0i32`), so a cast judged redundant while the
        // operand was i64 is deleted just as it starts to widen an i32
        // (B-2026-11-17-140).
        let refused = !t.errors.is_empty()
            || pipeline
                .ownership
                .as_ref()
                .is_some_and(|o| !o.errors.is_empty() || !o.core_errors.is_empty())
            || pipeline
                .resolved
                .as_ref()
                .is_some_and(|r| !r.errors.is_empty())
            // A note is not an error: a mutual-recursion group's L0002 sits
            // in the effect errors and held every such fix back
            // (B-2026-11-18-65).
            || pipeline.effects.as_ref().is_some_and(|e| {
                e.errors
                    .iter()
                    .any(|x| crate::effectchecker::kind_blocks_production(&x.kind))
            });
        //
        // `lossless_cast` and `redundant_cast` wait the same way for a pass
        // with no `redundant_suffix` fix: each is right alone, but a cast
        // read as lossless against a suffixed literal's type stops being so
        // once the suffix goes, and the two together leave the literal and
        // every store into it at the narrower default (`vec![0i64; n]` and
        // `t[i] = x as i64` fixed into an `i32` table that overflows,
        // B-2026-11-17-128). The next pass judges the cast afresh.
        let suffix_dropped = t
            .warnings
            .iter()
            .any(|e| e.fix_it.is_some() && e.lint_name.as_deref() == Some("redundant_suffix"));
        fixes.anchored(t.warnings.iter().filter_map(|e| {
            if refused
                && matches!(
                    e.lint_name.as_deref(),
                    Some("redundant_clone" | "redundant_cast" | "lossless_cast")
                )
            {
                return None;
            }
            if suffix_dropped
                && matches!(
                    e.lint_name.as_deref(),
                    Some("lossless_cast") | Some("redundant_cast")
                )
            {
                return None;
            }
            e.fix_it.as_ref().map(|f| {
                let edit = crate::resolver::TextEdit {
                    offset: f.span.offset,
                    length: f.span.length,
                    replacement: f.replacement.clone(),
                };
                (e.span.offset, edit)
            })
        }));
        fixes.lock_trait_params(&t.trait_locked_params);
        fixes.hold_fixes_awaiting(&t.fix_awaits_binding, source);
    }
}

/// The fixes for `filename` when it is a module of a package, from the
/// package's view of it rather than the file alone, which cannot see the
/// sibling modules it imports and so offers a `did you mean` for every name
/// they declare (B-2026-10-25-26). A resolve refusal is the package's own,
/// so its fixes are the module's; otherwise the fixes are those of the v2
/// check of the package's combined source that `karac check` and `karac run`
/// make, mapped back to this file. A fix that lands in another module, or
/// where the copy's offsets are not the file's, is left for a `karac fix` of
/// that file; an import is added only to the module whose use asks for it. `None` when the file is no package's module, the package is a
/// lone `src/main.kara`, or no package view can be formed: the file is then
/// fixed on its own, as before.
fn package_member_fixes(
    filename: &str,
    source: &str,
    cli: &crate::lints::CliLintOverrides,
) -> Option<FixSet> {
    if std::env::var_os("KARAC_D5_MIGRATE").is_some() {
        return None;
    }
    let root = super::run_check_cmds::package_root_of_member(filename)?;
    let mf = manifest::load_from_root(&root).ok();
    let mut lints = cli.clone();
    if let Some(m) = &mf {
        lints.apply_manifest_lints(&m.lints);
    }
    let platform = super::build_cmds::walk_platform_for_target(crate::target::active_target());
    let this = std::path::Path::new(filename);
    // A test companion is not in the package check, so its fixes come from
    // the check with the companions merged in (B-2026-11-13-42): its import
    // fixes from the module check, and the rest (a library import its use
    // lacks, B-2026-11-27-16) from the combined source with the tests in.
    let tests = filename.ends_with("_test.kara");
    let pc = if tests {
        let pc = super::build_cmds::package_check_with_tests(&root, &lints, platform).ok()?;
        if !pc.parse_errors.is_empty() {
            return Some(FixSet::default());
        }
        pc
    } else {
        let pc = super::build_cmds::package_check_on(&root, &lints, platform).ok()?;
        if pc.lone_entry(&root).is_some() || !pc.parse_errors.is_empty() {
            return None;
        }
        pc
    };
    let mut fixes = FixSet::default();
    if !pc.refuses_only_by_type() {
        let (singles, groups) = pc.resolve_fixes_of(this);
        fixes.singles(singles);
        fixes.groups(groups.iter());
        return Some(fixes);
    }
    fixes.singles(pc.boundary_type_fixes_of(this));
    let files = super::project_v2::source_files(&pc.tree, tests).ok()?;
    // A test case's body is checked as `karac test` checks it, as a
    // function, so its fixes are found: the cases are otherwise not resolved
    // at all (B-2026-11-27-93).
    let cases = |_: usize, f: &super::project_v2::SourceFile<'_>| match tests {
        true => super::test_v2::test_cases_as_functions(f),
        false => Vec::new(),
    };
    let a = super::project_v2::amalgamate(&pc.tree, &files, cases, "").ok()?;
    // With the companions merged in, the check is named as the test file
    // it fixes, so its `test` blocks are where `karac test` reads them.
    let entry = if tests {
        filename.to_string()
    } else {
        super::project_v2::shown(&pc.tree.modules[pc.tree.root].file)
    };
    let mut pipeline = Pipeline::new(&entry, &a.text)
        .with_lint_overrides(lints)
        .strict_core()
        .with_library();
    if let Some(m) = &mf {
        pipeline.profile = m.profile;
        pipeline.profile_config = m.profile_config.clone();
    }
    a.package_effects_into(&mut pipeline.profile_config);
    pipeline.run_all_checks();
    let mut all = FixSet::default();
    collect_fixes(&pipeline, &a.text, &mut all);

    let canonical = std::fs::canonicalize(this).ok()?;
    let is_this = |file: &str| std::fs::canonicalize(file).is_ok_and(|f| f == canonical);
    // The edit at the same place in this file, when it lands inside a
    // stretch of the file's copy that reads as the file does: a rename
    // earlier in the copy shifts the place, not the text (B-2026-11-27-93).
    let map = |e: &crate::resolver::TextEdit| {
        let (file, offset) = a.locate_original(e.offset, e.length)?;
        let end = offset.checked_add(e.length)?;
        (is_this(file) && a.text.get(e.offset..e.offset + e.length) == source.get(offset..end))
            .then(|| crate::resolver::TextEdit {
                offset,
                length: e.length,
                replacement: e.replacement.clone(),
            })
    };
    let mut elsewhere = std::collections::BTreeSet::new();
    let mut ids: Vec<usize> = all.edits.iter().map(|(id, _)| *id).collect();
    ids.dedup();
    for id in ids {
        let group: Vec<_> = all
            .edits
            .iter()
            .filter(|(i, _)| *i == id)
            .map(|(_, e)| e)
            .collect();
        // A fix whose edits all land here is this file's, wherever its
        // diagnostic is (a `#[derive]` on a struct declared here that a use
        // in another module asks for), except an import: the module that
        // uses the item imports it, and the combined text adds it at its
        // top, which is the first file's.
        let imports = group
            .iter()
            .all(|e| e.replacement.trim_start().starts_with("import "));
        let ours = !imports
            || all
                .anchors
                .get(&id)
                .is_none_or(|at| a.locate_offset(*at).is_some_and(|(file, _)| is_this(file)));
        match group.iter().map(|e| map(e)).collect::<Option<Vec<_>>>() {
            Some(mapped) if ours => fixes.groups([&mapped]),
            _ => {
                elsewhere.insert(id);
            }
        }
    }
    // A package-wide `karac fix` visits the file each names anyway.
    if !elsewhere.is_empty() && !FIXING_PACKAGE.load(std::sync::atomic::Ordering::Relaxed) {
        eprintln!(
            "note: {} fix(es) of the package at `{}` lie outside {filename}; run `karac fix` \
             on the file each names",
            elsewhere.len(),
            root.display(),
        );
    }
    Some(fixes)
}

/// The fixes `karac fix` collects, each edit tagged with the fix it belongs
/// to so a multi-edit envelope is kept or dropped whole.
/// The parser recovers a Rust-style `!x` as `not x` before any type is
/// known, and on an integer operand `not` is a new error whose own fix is the
/// complement `~` (B-2026-10-13-16). So `karac fix` looks one pass ahead: it
/// checks the source with this pass's parse fixes applied and, where the
/// checker asks for `~` in place of a `not` that one of them wrote, writes
/// `~` now. Nothing changes when that source does not parse or check.
fn complement_integer_bangs(filename: &str, source: &str, fixes: &mut FixSet) {
    let is_bang = |e: &crate::resolver::TextEdit| {
        e.length == 1
            && source.get(e.offset..e.offset + 1) == Some("!")
            && e.replacement.trim_end() == "not"
    };
    if !fixes.edits.iter().any(|(_, e)| is_bang(e)) {
        return;
    }
    let deduped = dedupe_fixes(fixes.edits.clone());
    let Some(patched) = apply_edits(source, deduped.iter().map(|(_, e)| e)) else {
        return;
    };
    let mut pipeline = Pipeline::new(filename, &patched)
        .strict_core()
        .with_library();
    if pipeline.has_parse_errors() {
        return;
    }
    pipeline.run_all_checks();
    let Some(typed) = pipeline.typed.as_ref() else {
        return;
    };
    let complements: std::collections::HashSet<usize> = typed
        .errors
        .iter()
        .filter_map(|e| e.fix_it.as_ref())
        .filter(|f| f.replacement == "~")
        .map(|f| f.span.offset)
        .collect();
    for (_, edit) in fixes.edits.iter_mut().filter(|(_, e)| is_bang(e)) {
        // Where this edit's `not` starts in the patched source: shifted by
        // every applied edit before it.
        let at = deduped
            .iter()
            .filter(|(_, e)| e.offset < edit.offset)
            .fold(edit.offset as isize, |at, (_, e)| {
                at + e.replacement.len() as isize - e.length as isize
            });
        if complements.contains(&(at as usize)) {
            edit.replacement = "~".to_string();
        }
    }
}

/// The offsets of the `!` operators whose fix [`complement_integer_bangs`]
/// turns into the complement `~`, so `karac check`'s JSON carries the
/// replacement `karac fix` writes (B-2026-10-29-29). Empty when the parse
/// wrote no `not` for a `!`, or the pipeline has no single source text.
pub(super) fn complemented_bangs(pipeline: &Pipeline) -> std::collections::HashSet<usize> {
    let Some(source) = pipeline.source.as_deref() else {
        return Default::default();
    };
    let mut fixes = FixSet::default();
    fixes.singles(pipeline.parsed.fix_edits.values().cloned());
    fixes.groups(pipeline.parsed.fix_diffs.values());
    complement_integer_bangs(&pipeline.filename, source, &mut fixes);
    fixes
        .edits
        .iter()
        .filter(|(_, e)| e.replacement == "~")
        .map(|(_, e)| e.offset)
        .collect()
}

#[derive(Default)]
struct FixSet {
    edits: Vec<(usize, crate::resolver::TextEdit)>,
    next: usize,
    /// The offset of the diagnostic each fix answers, where it is known:
    /// a package member keeps only the fixes for its own diagnostics.
    anchors: std::collections::HashMap<usize, usize>,
}

impl FixSet {
    fn anchored(&mut self, edits: impl IntoIterator<Item = (usize, crate::resolver::TextEdit)>) {
        for (at, e) in edits {
            self.anchors.insert(self.next, at);
            self.singles([e]);
        }
    }

    fn anchored_groups(
        &mut self,
        groups: &rustc_hash::FxHashMap<crate::resolver::SpanKey, Vec<crate::resolver::TextEdit>>,
    ) {
        for (key, g) in groups {
            self.anchors.insert(self.next, key.0);
            self.groups([g]);
        }
    }

    /// A fix whose premise is what a binding is waits for the next check
    /// when another fix of this round rewrites that binding's own `let`:
    /// `g[a] = list` offers `.clone()` because `list` borrows its value,
    /// and `.cloned()` written into `let mut list = g.get(a).unwrap_or(..)`
    /// in the same round makes `list` own it, so the `.clone()` would copy
    /// the whole `Vec` for nothing, with no lint left to say so
    /// (B-2026-11-21-47). `awaits` maps the waiting fix's diagnostic to its
    /// binding; the `let` runs from the binding to its `;`.
    fn hold_fixes_awaiting(&mut self, awaits: &rustc_hash::FxHashMap<usize, usize>, source: &str) {
        if awaits.is_empty() {
            return;
        }
        let mut held = std::collections::HashSet::new();
        for (id, anchor) in &self.anchors {
            let Some(&binding) = awaits.get(anchor) else {
                continue;
            };
            // Only a `let`'s binding: one a `match` arm or a `for` pattern
            // binds is not rewritten by an edit to a statement.
            let start = source
                .get(..binding)
                .and_then(|before| before.rfind([';', '{', '}']))
                .map_or(0, |i| i + 1);
            // Comment lines above the `let` are not part of it (kata 1813).
            let is_let = source.get(start..binding).is_some_and(|head| {
                let mut head = head.trim_start();
                while head.starts_with("//") {
                    head = head.find('\n').map_or("", |i| &head[i + 1..]).trim_start();
                }
                head.strip_prefix("let")
                    .is_some_and(|rest| rest.starts_with(char::is_whitespace))
            });
            if !is_let {
                continue;
            }
            let end = source
                .get(binding..)
                .and_then(|rest| rest.find(';'))
                .map_or(source.len(), |i| binding + i);
            let in_let = |e: &crate::resolver::TextEdit| (binding..=end).contains(&e.offset);
            // A fix that itself edits the `let` is not waiting on it.
            if self.edits.iter().any(|(own, e)| own == id && in_let(e)) {
                continue;
            }
            if self.edits.iter().any(|(other, e)| other != id && in_let(e)) {
                held.insert(*id);
            }
        }
        self.edits.retain(|(id, _)| !held.contains(id));
    }

    /// An `own` written on a trait impl method's parameter that the trait
    /// borrows is refused by E0288, whose fix takes it off again, so the two
    /// alternate pass after pass (B-2026-11-18-66). Such a fix writes `own`
    /// on the trait's parameter too, as one fix, or is left out when the
    /// trait's declaration cannot take it.
    fn lock_trait_params(&mut self, locked: &rustc_hash::FxHashMap<usize, Option<usize>>) {
        let mut extra = Vec::new();
        let mut gone = std::collections::HashSet::new();
        for (id, e) in &self.edits {
            if e.length != 0 || e.replacement != "own " {
                continue;
            }
            match locked.get(&e.offset) {
                Some(Some(at)) => extra.push((
                    *id,
                    crate::resolver::TextEdit {
                        offset: *at,
                        length: 0,
                        replacement: "own ".to_string(),
                    },
                )),
                Some(None) => {
                    gone.insert(*id);
                }
                None => {}
            }
        }
        self.edits.extend(extra);
        self.edits.retain(|(id, _)| !gone.contains(id));
    }

    fn singles(&mut self, edits: impl IntoIterator<Item = crate::resolver::TextEdit>) {
        for e in edits {
            self.edits.push((self.next, e));
            self.next += 1;
        }
    }

    fn groups<'g>(&mut self, groups: impl IntoIterator<Item = &'g Vec<crate::resolver::TextEdit>>) {
        for g in groups {
            self.edits.extend(g.iter().cloned().map(|e| (self.next, e)));
            self.next += 1;
        }
    }
}

/// The edits to apply, sorted by descending offset so that applying them in
/// order does not invalidate the offsets of later ones.
///
/// Two diagnostics can ask for the same edit (a move out of a borrowed place
/// and a use after that move both clone at the move site); it is applied once,
/// or a zero-length insertion lands twice (`k.clone().clone()`).
///
/// Two different fixes that overlap, or that both insert at one offset (whose
/// order would be arbitrary: `par ` and `#[derive(Copy)]` ahead of the same
/// `struct`), conflict. The later one is left out whole, so a multi-edit
/// envelope is never half applied; at one offset, a multi-edit migration is
/// kept ahead of a single edit.
fn dedupe_fixes(
    mut edits: Vec<(usize, crate::resolver::TextEdit)>,
) -> Vec<(usize, crate::resolver::TextEdit)> {
    let mut sizes: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    for (f, _) in &edits {
        *sizes.entry(*f).or_default() += 1;
    }
    edits.sort_by_key(|(f, e)| (std::cmp::Reverse(e.offset), std::cmp::Reverse(sizes[f])));
    let mut dropped: std::collections::HashSet<usize> = std::collections::HashSet::new();
    loop {
        let mut deduped: Vec<(usize, crate::resolver::TextEdit)> = Vec::new();
        let mut seen: std::collections::HashSet<(usize, usize, String)> =
            std::collections::HashSet::new();
        let mut conflict = None;
        for (fix, edit) in edits.iter().filter(|(f, _)| !dropped.contains(f)) {
            if !seen.insert((edit.offset, edit.length, edit.replacement.clone())) {
                continue;
            }
            if let Some((last_fix, last)) = deduped.last() {
                let end = edit.offset.saturating_add(edit.length);
                let same_spot = edit.offset == last.offset
                    && (edit.length == 0 || last.length == 0)
                    && last_fix != fix;
                if end > last.offset || same_spot {
                    conflict = Some(*fix);
                    break;
                }
            }
            deduped.push((*fix, edit.clone()));
        }
        match conflict {
            Some(f) => {
                dropped.insert(f);
            }
            None => return deduped,
        }
    }
}

/// When `edits` together parse worse than `before` errors: try each fix (all
/// edits sharing an id) alone, leave out the ones that break the parse by
/// themselves, and return the rewrite from the rest with the number of edits
/// kept and the edits skipped, in source order. `None` when nothing is left
/// or the rest still parse worse.
/// A parse's errors, and how many of them no fix covers. A text parses
/// worse than another when it has more errors AND more errors with no fix:
/// a fix that uncovers fixable diagnostics (`matches!(x, E::V { .. })`
/// rewritten into a `match` whose `E::V` paths each report their `::`) makes
/// progress, while a corrupting edit leaves errors nothing fixes
/// (B-2026-11-27-93).
#[derive(Clone, Copy)]
struct ParseCount {
    errors: usize,
    unfixed: usize,
}

impl ParseCount {
    fn of(parsed: &crate::parser::ParseResult) -> ParseCount {
        let unfixed = parsed
            .errors
            .iter()
            .filter(|e| {
                let key = crate::resolver::SpanKey::from_span(&e.span);
                !parsed.fix_edits.contains_key(&key) && !parsed.fix_diffs.contains_key(&key)
            })
            .count();
        ParseCount {
            errors: parsed.errors.len(),
            unfixed,
        }
    }

    fn worse(self, text: &str) -> bool {
        let after = ParseCount::of(&crate::parse(text));
        after.errors > self.errors && after.unfixed > self.unfixed
    }
}

fn drop_unparseable_fixes<'e>(
    source: &str,
    before: ParseCount,
    edits: &'e [(usize, crate::resolver::TextEdit)],
) -> Option<(String, usize, Vec<&'e crate::resolver::TextEdit>)> {
    let bad: std::collections::HashSet<usize> = edits
        .iter()
        .map(|(f, _)| *f)
        .filter(|id| {
            apply_edits(
                source,
                edits.iter().filter(|(f, _)| f == id).map(|(_, e)| e),
            )
            .is_none_or(|alone| before.worse(&alone))
        })
        .collect();
    let kept: Vec<_> = edits.iter().filter(|(f, _)| !bad.contains(f)).collect();
    if kept.is_empty() {
        return None;
    }
    let rewritten = apply_edits(source, kept.iter().map(|(_, e)| e))?;
    if before.worse(&rewritten) {
        return None;
    }
    let skipped = edits
        .iter()
        .rev()
        .filter(|(f, _)| bad.contains(f))
        .map(|(_, e)| e)
        .collect();
    Some((rewritten, kept.len(), skipped))
}

/// `source` with `edits` (sorted by descending offset, non-overlapping)
/// applied, or `None` when one would write past the end.
fn apply_edits<'e>(
    source: &str,
    edits: impl Iterator<Item = &'e crate::resolver::TextEdit>,
) -> Option<String> {
    let mut out = source.to_string();
    for edit in edits {
        let end = edit.offset.checked_add(edit.length)?;
        if end > out.len() || !out.is_char_boundary(edit.offset) || !out.is_char_boundary(end) {
            return None;
        }
        out.replace_range(edit.offset..end, &edit.replacement);
    }
    Some(out)
}

// `byte_offset_to_line_col` was promoted to `crate::byte_offset_to_line_col`
// in `src/lib.rs` so codegen's debugger-contract metadata emission can reuse
// it. The cli still calls it from `apply_fixes` below; the rename is a single
// crate-path tweak with no behavior change.

/// Implementation of `karac migrate shared-to-par <Type>` — phase-7
/// L215a foundation slice. Locates the `shared struct <Type>` definition
/// in the parsed source, runs the L201a type-definition rewrite via
/// [`crate::ownership::build_fix_diff_edits`], and prints (dry-run) or
/// writes (`--apply`) the resulting edits.
///
/// **Scope (v1, L215a–L215b4).** Type-definition rewrite (keyword rename
/// `shared` → `par`, `mut ` strip per mut field, `Mutex[T]` wrap per mut
/// field) plus consumer-site `lock()` guard wraps across every
/// read/write of bindings of `<Type>` — annotated bindings (L215b1),
/// guard wrap shape + read-site rewrite (L215b2, B-2026-11-16-285), typecheck-
/// resolved inferred bindings + mutating-method-call wraps (L215b3), and
/// cross-file workspace walk (L215b4). When the file argument is omitted,
/// the tool discovers the project root via `kara.toml`, walks every
/// `.kara` module under `src/`, and runs the per-file rewrite pipeline
/// against each.
///
/// **Workspace dirty-check** (`--apply` only). When `--apply` is set
/// without `--force`, the tool refuses to run if `git status --porcelain`
/// reports any modifications. The check shells out to `git`; absence
/// of `git` (or running outside a repo) is treated as "no dirt to
/// guard against" rather than an error — the guard is opportunistic,
/// not load-bearing. `--force` bypasses the check unconditionally.
/// In project-mode the check runs from the project root; in single-
/// file mode it runs from the file's parent directory.
pub(super) fn cmd_migrate(
    type_name: &str,
    apply: bool,
    force: bool,
    file: Option<&str>,
    atomic: bool,
) {
    match file {
        Some(f) => cmd_migrate_single_file(type_name, apply, force, f),
        None => cmd_migrate_project(type_name, apply, force, atomic),
    }
}

/// Single-file migration (L215a–b3 surface). When the user passes
/// `<file.kara>` explicitly, only that file is parsed + rewritten — the
/// struct definition must live in the named file or the tool errors.
pub(super) fn cmd_migrate_single_file(type_name: &str, apply: bool, force: bool, filename: &str) {
    let source = read_source(filename);
    let outcome = compute_migration_edits_for_file(filename, &source, type_name);
    match outcome {
        FileMigrationOutcome::ParseFailed(msgs) => {
            for m in &msgs {
                eprintln!("{m}");
            }
            process::exit(1);
        }
        FileMigrationOutcome::WrongKind => {
            eprintln!(
                "error: `{type_name}` is not a `shared struct` — `karac migrate shared-to-par` only applies to `shared struct` definitions (run `karac fix` on a `par {{ ... }}` diagnostic instead)"
            );
            process::exit(1);
        }
        FileMigrationOutcome::NoStructDef => {
            eprintln!(
                "error: no struct named `{type_name}` found in `{filename}` — `karac migrate shared-to-par` rewrites the type definition in place, so the type must be defined in the migration file"
            );
            process::exit(1);
        }
        FileMigrationOutcome::Ok(plan) => {
            if plan.edits.is_empty() {
                println!("(no migration edits needed for `{type_name}` in {filename})");
                return;
            }
            if apply && !force && workspace_has_uncommitted_changes(filename) {
                eprintln!(
                    "error: workspace has uncommitted changes — refusing to run `karac migrate --apply` without `--force`"
                );
                eprintln!(
                    "       commit or stash pending work first, or re-run with `--force` to bypass the guard."
                );
                process::exit(1);
            }
            verify_and_emit_migrations(std::slice::from_ref(&plan), apply);
            if !apply {
                println!(
                    "(dry-run — re-run with `--apply` to write changes; consumer-site lock-block wraps cover assign / compound-assign writes, reads, and mutating method calls against bindings of `{type_name}` in this file — including type-inferred bindings when the file typechecks. Cross-file walks now run by default when `<file>` is omitted; see project-mode below)"
                );
            }
        }
    }
}

/// Project-mode migration (L215b4). Discovers the project root via
/// `kara.toml`, walks every module under `src/`, runs the per-file
/// rewrite pipeline against each, and aggregates the results. Exactly
/// one walked file must contain `shared struct <Type>`; zero or more
/// than one is a hard error. Files with no edits are silently skipped.
///
/// The pass is two-stage so that consumer-only modules participate:
/// the def-file's mut-field set is collected first, then every file's
/// consumer rewrite runs with that set (using
/// [`build_consumer_rewrite_edits_with_mut_fields`]).
pub(super) fn cmd_migrate_project(type_name: &str, apply: bool, force: bool, atomic: bool) {
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: cannot read current directory: {e}");
            process::exit(1);
        }
    };
    let Some(root) = manifest::discover_project_root(&cwd) else {
        eprintln!(
            "error: `karac migrate shared-to-par` could not find a `kara.toml` in the current directory or any ancestor — run from inside a project, or pass an explicit `<file.kara>` argument for single-file mode"
        );
        process::exit(1);
    };
    let walked = match walker::walk_project(&root, WalkerOpts::default()) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("error: cannot walk project at `{}`: {}", root.display(), e);
            process::exit(1);
        }
    };

    // Stage 1: parse every file (resolve + typecheck for type_ctx), find
    // the def-file, and collect its mut-field set. Parse errors abort —
    // a file that doesn't parse can't be safely rewritten. Typecheck
    // errors degrade gracefully (L215b3 "manual at the review step").
    struct PreparedFile {
        filename: String,
        source: String,
        pipeline: Pipeline,
        has_shared_def: bool,
        has_wrong_kind: bool,
        /// The module's typecheck with its imports resolved; preferred over
        /// `pipeline.typed`, which typechecks the file on its own.
        module_typed: Option<TypeCheckResult>,
    }
    let mut module_types = package_module_type_results(&root).unwrap_or_default();
    let mut prepared: Vec<PreparedFile> = Vec::new();
    for module in &walked.modules {
        let filename = module.file.to_string_lossy().into_owned();
        let source = match std::fs::read_to_string(&module.file) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error: cannot read `{}`: {e}", module.file.display());
                process::exit(1);
            }
        };
        let mut pipeline = Pipeline::new(&filename, &source).strict_core();
        if pipeline.has_parse_errors() {
            for err in &pipeline.parsed.errors {
                eprintln!(
                    "error[{}]: {}:{}:{}: {}",
                    err.kind.code(),
                    filename,
                    err.span.line,
                    err.span.column,
                    err.message
                );
            }
            process::exit(1);
        }
        pipeline.resolve();
        pipeline.typecheck();
        let struct_def = pipeline
            .parsed
            .program
            .items
            .iter()
            .find_map(|it| match it {
                Item::StructDef(s) if s.name == type_name => Some(s),
                _ => None,
            });
        let (has_shared_def, has_wrong_kind) = match struct_def {
            Some(s) if s.is_shared => (true, false),
            Some(_) => (false, true),
            None => (false, false),
        };
        let module_typed = module_types.remove(&module.file);
        prepared.push(PreparedFile {
            filename,
            source,
            pipeline,
            has_shared_def,
            has_wrong_kind,
            module_typed,
        });
    }

    let def_files: Vec<&PreparedFile> = prepared.iter().filter(|p| p.has_shared_def).collect();
    let wrong_kind_files: Vec<&PreparedFile> =
        prepared.iter().filter(|p| p.has_wrong_kind).collect();
    if def_files.is_empty() && !wrong_kind_files.is_empty() {
        eprintln!(
            "error: `{type_name}` is not a `shared struct` (found a non-shared definition in `{}`) — `karac migrate shared-to-par` only applies to `shared struct` definitions",
            wrong_kind_files[0].filename
        );
        process::exit(1);
    }
    if def_files.is_empty() {
        eprintln!(
            "error: no `shared struct {type_name}` found in any module under `{}/src/` — `karac migrate shared-to-par` rewrites the type definition in place, so the type must be defined somewhere in the project",
            root.display()
        );
        process::exit(1);
    }
    if def_files.len() > 1 {
        let names: Vec<String> = def_files.iter().map(|p| p.filename.clone()).collect();
        eprintln!(
            "error: multiple `shared struct {type_name}` definitions found across the project ({} files); each migration target must be unique. Files: {}",
            def_files.len(),
            names.join(", ")
        );
        process::exit(1);
    }

    // Stage 1b: compute per-field Atomic/Mutex classification (L215c).
    // On by default; `--no-atomic` clears `atomic` and restores the
    // L215a–b4 behavior (every mut field is Mutex[T] and the consumer-
    // rewrite wraps every site). Project-mode only — single-file mode
    // lacks workspace visibility for the "every write is a bare `=`
    // assign" judgment, so its `atomic` is always false.
    let mut_fields = crate::ownership::collect_struct_mut_field_names(
        type_name,
        &def_files[0].pipeline.parsed.program.items,
    );
    let field_kinds: std::collections::HashMap<String, crate::ownership::FieldWrapKind> = if atomic
    {
        let project_files: Vec<crate::ownership::ProjectMigrationFile<'_>> = prepared
            .iter()
            .map(|f| crate::ownership::ProjectMigrationFile {
                program_items: &f.pipeline.parsed.program.items,
                type_ctx: f
                    .module_typed
                    .as_ref()
                    .or(f.pipeline.typed.as_ref())
                    .map(|t| crate::ownership::ConsumerRewriteTypeCtx {
                        pattern_binding_types: &t.pattern_binding_types,
                        method_callee_types: &t.method_callee_types,
                    }),
            })
            .collect();
        crate::ownership::classify_field_wrap_kinds(
            type_name,
            &mut_fields,
            &def_files[0].pipeline.parsed.program.items,
            &project_files,
        )
    } else {
        std::collections::HashMap::new()
    };
    // L215c-cons — Atomic-classified fields' consumer sites are now
    // auto-rewritten by `build_consumer_rewrite_edits_with_mut_fields`:
    // bare `c.f = v` writes become `c.f.store(v)`
    // and bare `c.f` reads become `c.f.load()`.
    // The Mutex-classified fields continue to receive the lock-wrap
    // shape from the same walker. Pass the full mut-fields set as the
    // rewrite target and the Atomic subset as the dispatch discriminator.
    let atomic_fields: std::collections::HashSet<String> = field_kinds
        .iter()
        .filter_map(|(name, k)| match k {
            crate::ownership::FieldWrapKind::Atomic => Some(name.clone()),
            crate::ownership::FieldWrapKind::Mutex => None,
        })
        .collect();
    let atomic_field_count = atomic_fields.len();

    // Stage 2: run the type-def + consumer rewrite per file with the
    // classifier-aware emitter for the type def, and the Mutex-only
    // subset for the consumer wrap.
    let mut plans: Vec<FileMigrationPlan> = Vec::with_capacity(prepared.len());
    for file in &prepared {
        let typedef_edits = if file.has_shared_def {
            crate::ownership::build_fix_diff_edits_with_field_kinds(
                type_name,
                crate::ownership::BindingKind::Shared,
                &file.pipeline.parsed.program.items,
                &field_kinds,
            )
        } else {
            Vec::new()
        };
        let type_ctx = file
            .module_typed
            .as_ref()
            .or(file.pipeline.typed.as_ref())
            .map(|t| crate::ownership::ConsumerRewriteTypeCtx {
                pattern_binding_types: &t.pattern_binding_types,
                method_callee_types: &t.method_callee_types,
            });
        let consumer_edits = crate::ownership::build_consumer_rewrite_edits_with_mut_fields(
            type_name,
            &file.pipeline.parsed.program.items,
            type_ctx,
            &mut_fields,
            &atomic_fields,
        );
        let mut edits: Vec<crate::resolver::TextEdit> = typedef_edits;
        edits.extend(consumer_edits);
        edits.sort_by_key(|e| std::cmp::Reverse(e.offset));
        edits.dedup_by(|a, b| {
            a.offset == b.offset && a.length == b.length && a.replacement == b.replacement
        });
        if edits.is_empty() {
            continue;
        }
        plans.push(FileMigrationPlan {
            filename: file.filename.clone(),
            source: file.source.clone(),
            edits,
        });
    }

    if plans.is_empty() {
        println!(
            "(no migration edits needed for `{type_name}` across {} module(s) under {})",
            walked.modules.len(),
            root.display()
        );
        return;
    }

    if apply && !force && workspace_has_uncommitted_changes(&root.to_string_lossy()) {
        eprintln!(
            "error: workspace has uncommitted changes — refusing to run `karac migrate --apply` without `--force`"
        );
        eprintln!(
            "       commit or stash pending work first, or re-run with `--force` to bypass the guard."
        );
        process::exit(1);
    }

    let total_edits: usize = plans.iter().map(|p| p.edits.len()).sum();
    if !apply {
        println!(
            "would apply {total_edits} migration edit(s) across {} file(s) for `{type_name}`:",
            plans.len()
        );
    }
    verify_and_emit_migrations(&plans, apply);
    if !apply {
        println!(
            "(dry-run — re-run with `--apply` to write changes; consumer-site lock-block wraps cover assign / compound-assign writes, reads, and mutating method calls against bindings of `{type_name}` across the project — including type-inferred bindings in each file that typechecks)"
        );
        if atomic_field_count > 0 {
            println!(
                "(note: {atomic_field_count} field(s) on `{type_name}` were classified as `Atomic[T]` — their consumer assigns rewritten to `.store(v)` and reads rewritten to `.load()`)"
            );
        }
    } else if atomic_field_count > 0 {
        println!(
            "(note: {atomic_field_count} field(s) on `{type_name}` were rewritten as `Atomic[T]` — their consumer assigns auto-rewritten to `.store(v)` and reads to `.load()`)"
        );
    }
}

/// Outcome of running the migration pipeline against a single file.
pub(super) enum FileMigrationOutcome {
    /// Parse failed; the inner messages are pre-formatted error lines.
    ParseFailed(Vec<String>),
    /// A struct named `<Type>` exists in this file but is not a
    /// `shared struct` (`shared-to-par` is the only migration kind today,
    /// so a plain struct of the same name is "you ran the wrong tool").
    WrongKind,
    /// No struct named `<Type>` in this file. Single-file mode treats
    /// this as a hard error (the def must live in the migration file);
    /// project-mode bypasses this enum entirely and computes consumer
    /// edits via [`build_consumer_rewrite_edits_with_mut_fields`].
    NoStructDef,
    /// File defines `shared struct <Type>` and edits were computed.
    Ok(FileMigrationPlan),
}

/// Per-file rewrite payload — `filename` + `source` are carried through
/// so the emitter can compute line/column previews and the apply path
/// can write the rewritten bytes back without re-reading.
pub(super) struct FileMigrationPlan {
    filename: String,
    source: String,
    edits: Vec<crate::resolver::TextEdit>,
}

/// Run the parse → resolve → typecheck → rewrite pipeline against a
/// single file's source. Shared between single-file and project-mode
/// entry points. The struct-definition lookup happens here so the
/// caller can distinguish the three "no struct def in this file" /
/// "struct def is a plain struct" / "struct def is shared" cases.
pub(super) fn compute_migration_edits_for_file(
    filename: &str,
    source: &str,
    type_name: &str,
) -> FileMigrationOutcome {
    let mut pipeline = Pipeline::new(filename, source);
    if pipeline.has_parse_errors() {
        let msgs: Vec<String> = pipeline
            .parsed
            .errors
            .iter()
            .map(|err| {
                format!(
                    "error[{}]: {}:{}:{}: {}",
                    err.kind.code(),
                    filename,
                    err.span.line,
                    err.span.column,
                    err.message
                )
            })
            .collect();
        return FileMigrationOutcome::ParseFailed(msgs);
    }
    pipeline.resolve();
    pipeline.typecheck();

    let struct_def = pipeline
        .parsed
        .program
        .items
        .iter()
        .find_map(|it| match it {
            Item::StructDef(s) if s.name == type_name => Some(s),
            _ => None,
        });
    let has_shared_def = match struct_def {
        Some(s) if s.is_shared => true,
        Some(_) => return FileMigrationOutcome::WrongKind,
        None => false,
    };

    let typedef_edits = if has_shared_def {
        crate::ownership::build_fix_diff_edits(
            type_name,
            crate::ownership::BindingKind::Shared,
            &pipeline.parsed.program.items,
        )
    } else {
        Vec::new()
    };
    let type_ctx = pipeline
        .typed
        .as_ref()
        .map(|t| crate::ownership::ConsumerRewriteTypeCtx {
            pattern_binding_types: &t.pattern_binding_types,
            method_callee_types: &t.method_callee_types,
        });
    let consumer_edits = crate::ownership::build_consumer_rewrite_edits_in_program(
        type_name,
        &pipeline.parsed.program.items,
        type_ctx,
    );

    let mut edits: Vec<crate::resolver::TextEdit> = typedef_edits;
    edits.extend(consumer_edits);
    edits.sort_by_key(|e| std::cmp::Reverse(e.offset));
    edits.dedup_by(|a, b| {
        a.offset == b.offset && a.length == b.length && a.replacement == b.replacement
    });

    if has_shared_def {
        FileMigrationOutcome::Ok(FileMigrationPlan {
            filename: filename.to_string(),
            source: source.to_string(),
            edits,
        })
    } else {
        FileMigrationOutcome::NoStructDef
    }
}

/// Render the dry-run preview block or apply the plan to disk. Shared
/// between single-file and project-mode emitters so the per-file
/// output shape stays identical across both paths. The single-file
/// dry-run footer and the project-mode top-level header/footer are
/// emitted by the respective callers, not here.
pub(super) fn emit_migration_for_file(plan: &FileMigrationPlan, apply: bool) {
    let filename = &plan.filename;
    let source = &plan.source;
    let sorted = &plan.edits;
    if !apply {
        println!(
            "would apply {} migration edit(s) to {filename}:",
            sorted.len()
        );
        for edit in sorted.iter().rev() {
            let original = source
                .get(edit.offset..edit.offset.saturating_add(edit.length))
                .unwrap_or("<?>");
            let (line, col) = crate::byte_offset_to_line_col(source, edit.offset);
            let preview = if edit.length == 0 {
                format!("(insert) → `{}`", edit.replacement)
            } else {
                format!("`{}` → `{}`", original, edit.replacement)
            };
            println!("  {filename}:{line}:{col}: {preview}");
        }
        return;
    }

    let rewritten = migrated_text(plan);
    if let Err(e) = std::fs::write(filename, &rewritten) {
        eprintln!("error: failed to write {filename}: {e}");
        process::exit(1);
    }
    println!("applied {} migration edit(s) to {filename}", sorted.len());
}

/// The plan's file text with every edit applied. Exits when an edit runs past
/// the end of the file, before anything is written.
fn migrated_text(plan: &FileMigrationPlan) -> String {
    let mut rewritten = plan.source.clone();
    for edit in &plan.edits {
        let end = edit.offset.saturating_add(edit.length);
        if end > rewritten.len() {
            eprintln!(
                "error: migrate would write past end of file ({} > {}) — aborting without modifying {}",
                end,
                rewritten.len(),
                plan.filename
            );
            process::exit(1);
        }
        rewritten.replace_range(edit.offset..end, &edit.replacement);
    }
    // A field the migration wraps in `Mutex[T]` / `Atomic[T]` names a
    // `std.sync` item, which the program then imports.
    if let Some(fix) = crate::library_imports::missing_imports_edit(&rewritten) {
        let at = fix.span.offset.min(rewritten.len());
        rewritten.insert_str(at, &fix.replacement);
    }
    rewritten
}

/// The `error` diagnostics `karac check` reports for `text` as the file at
/// `filename`, one rendered line each.
fn migration_check_errors(filename: &str, text: &str) -> Vec<String> {
    crate::check_source_at(text, std::path::Path::new(filename))
        .into_iter()
        .filter(|d| d.severity == "error")
        .map(|d| {
            let code = d.code.map(|c| format!("[{c}]")).unwrap_or_default();
            format!(
                "error{code}: {filename}:{}:{}: {}",
                d.line, d.column, d.message
            )
        })
        .collect()
}

/// B-2026-11-16-285 — a migration must leave every file that checked clean
/// still checking clean. Dry run: check the migrated text in memory and say
/// what would break. `--apply`: write, re-check every file against the
/// rewritten package, and put every file back when one that was clean now
/// has errors. A file that already had errors is not held to it.
pub(super) fn verify_and_emit_migrations(plans: &[FileMigrationPlan], apply: bool) {
    let was_clean: Vec<bool> = plans
        .iter()
        .map(|p| migration_check_errors(&p.filename, &p.source).is_empty())
        .collect();
    if !apply {
        for plan in plans {
            emit_migration_for_file(plan, false);
        }
        // A dry run leaves the other files as they are on disk, so the
        // in-memory check is exact only for a single migrated file.
        if plans.len() == 1 && was_clean[0] {
            let errs = migration_check_errors(&plans[0].filename, &migrated_text(&plans[0]));
            if !errs.is_empty() {
                eprintln!(
                    "warning: the migrated {} would not check; `--apply` will refuse it:",
                    plans[0].filename
                );
                for e in &errs {
                    eprintln!("  {e}");
                }
            }
        }
        return;
    }
    for plan in plans {
        emit_migration_for_file(plan, true);
    }
    let mut broken: Vec<String> = Vec::new();
    for (plan, clean) in plans.iter().zip(&was_clean) {
        if !*clean {
            continue;
        }
        broken.extend(migration_check_errors(&plan.filename, &migrated_text(plan)));
    }
    if broken.is_empty() {
        return;
    }
    for plan in plans {
        if let Err(e) = std::fs::write(&plan.filename, &plan.source) {
            eprintln!("error: failed to restore {}: {e}", plan.filename);
        }
    }
    eprintln!(
        "error: the migrated code does not check, so every file was restored (this is a `karac migrate` bug; please report it):"
    );
    for e in &broken {
        eprintln!("  {e}");
    }
    process::exit(1);
}

/// Returns `true` when `git status --porcelain` reports any modified
/// or untracked files. The check is opportunistic — when `git` is
/// absent, the path isn't a git repo, or the invocation fails for any
/// other reason, the result is `false` (no guard rather than spurious
/// rejection). The intent is to prevent `karac migrate --apply` from
/// burying user work under a tool-applied diff, not to enforce a
/// universal pre-flight check.
pub(super) fn workspace_has_uncommitted_changes(filename: &str) -> bool {
    let working_dir = std::path::Path::new(filename)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let Ok(output) = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&working_dir)
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    !output.stdout.is_empty()
}

/// A `;` inserted to start a parameter list's named parameters, right after
/// a `,` (the receiver case, whose span the typechecker does not have),
/// takes that comma's place: `ref self, port` becomes `ref self; port`.
fn absorb_separator_before_semicolon(source: &str, edit: &mut crate::resolver::TextEdit) {
    if edit.length != 0 || !edit.replacement.starts_with(';') {
        return;
    }
    let Some(before) = source.get(..edit.offset) else {
        return;
    };
    let trimmed = before.trim_end();
    if let Some(comma) = trimmed.strip_suffix(',') {
        let start = comma.len();
        edit.length = edit.offset - start;
        edit.offset = start;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::TextEdit;

    fn edit(offset: usize, length: usize, replacement: &str) -> TextEdit {
        TextEdit {
            offset,
            length,
            replacement: replacement.to_string(),
        }
    }

    #[test]
    fn two_fixes_inserting_at_one_offset_keep_the_migration() {
        // Fix 0 inserts `#[derive(Copy)]` at the start of `struct`'s line; fix
        // 1 is a three-edit migration inserting `par ` there too. Applying
        // both would write `par #[derive(Copy)]`; the migration is kept and
        // the single edit is left out.
        let edits = vec![
            (0, edit(0, 0, "#[derive(Copy)]\n")),
            (1, edit(0, 0, "sync ")),
            (1, edit(20, 4, "")),
            (1, edit(30, 0, "Mutex[")),
            (2, edit(40, 0, ".clone()")),
        ];
        let kept: Vec<usize> = dedupe_fixes(edits).iter().map(|(f, _)| *f).collect();
        assert_eq!(kept, vec![2, 1, 1, 1]);
    }

    #[test]
    fn an_overlap_drops_the_whole_later_fix() {
        // Fix 0 overlaps fix 1's first edit, which is applied first (edits go
        // in descending offset order). Fix 0 is left out, and so is fix 2,
        // the same edit asked for twice: fix 1 is applied whole.
        let edits = vec![
            (0, edit(10, 5, "x")),
            (1, edit(12, 2, "y")),
            (1, edit(2, 0, "z")),
            (2, edit(10, 5, "x")),
        ];
        let kept: Vec<(usize, usize)> = dedupe_fixes(edits)
            .iter()
            .map(|(f, e)| (*f, e.offset))
            .collect();
        assert_eq!(kept, vec![(1, 12), (1, 2)]);
    }

    #[test]
    fn one_unparseable_fix_does_not_cost_the_others() {
        // `fn main() { let a = 1; let b = a; }`: fix 0 renames `b` to `c`,
        // fix 1 negates the `1`, and fix 2 inserts
        // `}` after `{`, which does not parse. Descending offsets, as
        // `cmd_fix` sorts them.
        let src = "fn main() { let a = 1; let b = a; }";
        let b_at = src.find("let b").unwrap() + 4;
        let one_at = src.find('1').unwrap();
        let edits = vec![
            (0, edit(b_at, 1, "c")),
            (1, edit(one_at, 0, "-")),
            (2, edit(11, 0, " }")),
        ];
        let (out, kept, skipped) = drop_unparseable_fixes(
            src,
            ParseCount {
                errors: 0,
                unfixed: 0,
            },
            &edits,
        )
        .expect("kept");
        assert_eq!(out, "fn main() { let a = -1; let c = a; }");
        assert_eq!(kept, 2);
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].replacement, " }");
    }

    #[test]
    fn a_multi_edit_fix_is_kept_or_dropped_whole() {
        // Fix 7 is two edits that only parse together: both are kept.
        let src = "fn main() { let a = 1; }";
        let one_at = src.find('1').unwrap();
        let edits = vec![
            (7, edit(one_at + 1, 0, ")")),
            (7, edit(one_at, 0, "(")),
            (8, edit(11, 0, " }")),
        ];
        let (out, kept, skipped) = drop_unparseable_fixes(
            src,
            ParseCount {
                errors: 0,
                unfixed: 0,
            },
            &edits,
        )
        .expect("kept");
        assert_eq!(out, "fn main() { let a = (1); }");
        assert_eq!(kept, 2);
        assert_eq!(skipped.len(), 1);
    }

    #[test]
    fn nothing_parseable_left_refuses() {
        let src = "fn main() { let a = 1; }";
        let edits = vec![(0, edit(11, 0, " }"))];
        assert!(drop_unparseable_fixes(
            src,
            ParseCount {
                errors: 0,
                unfixed: 0
            },
            &edits
        )
        .is_none());
    }
}
