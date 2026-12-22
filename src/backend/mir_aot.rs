//! An ahead-of-time build of the MIR backend's IR (redesign M2).
//!
//! [`compile_program_object`] compiles a MIR program to a native object
//! ([`compile_object`] does the same from the textual IR that
//! [`super::mir::compile_mir_ir`] produces); the caller links it with [`super::driver::link_executable`], which picks the runtime
//! archive the object needs. This is what `karac build --mir` runs.
//!
//! The IR defines the C `main` itself, so the object links as a program
//! with nothing else around it.

use inkwell::context::Context;
use inkwell::memory_buffer::MemoryBuffer;
use inkwell::module::Module;
use inkwell::passes::PassBuilderOptions;
use inkwell::targets::{FileType, TargetMachine};
use inkwell::types::BasicTypeEnum;
use inkwell::AddressSpace;
use std::path::Path;

mod carry_store;
mod overflow_flag;
mod select_branch;
mod split;
mod walk_carry;

/// The walk-index marker `walk_carry` carries or expands after the
/// passes (`src/backend/mir/table.rs` emits it).
pub(crate) const WALK_INDEX: &str = walk_carry::MARKER;

/// A walk's words, out of line through the passes so a loop that writes
/// nothing the table could be runs it once, then inlined
/// (`src/backend/mir/table.rs`).
pub(crate) const WALK_WORDS: &str = "karac.walk.words";

/// Compile `ir` to a native object at `obj`.
///
/// `opt` is the IR optimisation level, 0 to 3; at 0 no IR passes run.
pub fn compile_object(ir: &str, obj: &Path, opt: u8) -> Result<(), String> {
    let llcx = Context::create();
    // LLVM's copy of the range is NUL-terminated for the IR parser.
    let buf = MemoryBuffer::create_from_memory_range_copy(ir.as_bytes(), "main");
    let module = llcx
        .create_module_from_ir(buf)
        .map_err(|e| format!("parse IR: {}", e.to_string()))?;
    compile_module(&llcx, &module, obj, opt, true)
}

/// Compile `program` straight to a native object at `obj`, as
/// [`compile_object`] does with its IR, without printing the IR and parsing
/// it back (a large program's IR is megabytes). `keep_ll`, when given, is
/// where a copy of the IR is written (`KARAC_MIR_LL`).
pub fn compile_program_object(
    program: &crate::mir::interp::Program,
    tys: &crate::mir::TyInterner,
    obj: &Path,
    opt: u8,
    keep_ll: Option<&Path>,
) -> Result<(), String> {
    compile_program_object_with(program, tys, obj, opt, keep_ll, &[])
}

/// [`compile_program_object`] with the bodies `hot_swap` names called
/// through `karac_hotswap_table` (`--enable-hot-swap`,
/// [`super::mir::compile_mir_with`]).
pub fn compile_program_object_with(
    program: &crate::mir::interp::Program,
    tys: &crate::mir::TyInterner,
    obj: &Path,
    opt: u8,
    keep_ll: Option<&Path>,
    hot_swap: &[String],
) -> Result<(), String> {
    let mut t = std::time::Instant::now();
    let llcx = Context::create();
    // Keep the ordinary inliner for short call chains. Deep chains of
    // proven trivial forwarders cause repeated LLVM optimization of the
    // same call; resolve their terminal once (B-2026-12-03-89).
    let forwarder_depth = if opt >= 2
        && hot_swap.is_empty()
        && !crate::target::active_target_is_wasm()
        && !super::read_debug_info_env()
    {
        match std::env::var("KARAC_MIR_AOT_DIRECT_FORWARDERS").as_deref() {
            Ok("0") => None,
            Ok("1") => Some(1),
            _ => Some(32),
        }
    } else {
        None
    };
    let module = super::mir::compile_mir_with_forwarders(
        &llcx,
        "main",
        program,
        tys,
        hot_swap,
        forwarder_depth,
    )?;
    crate::mir::lower::phase_time("compile_mir", &mut t);
    if let Some(path) = keep_ll {
        let _ = std::fs::write(path, module.print_to_string().to_string());
    }
    // Opt-in experiment: avoid repeated inlining of a large call tree
    // proven to run at most once from the native entry point. Mark before
    // splitting, while all of the direct uses are still visible. The
    // dual-program path does not use this single-program entry point.
    if opt > 0
        && hot_swap.is_empty()
        && !crate::target::active_target_is_wasm()
        && !super::read_debug_info_env()
    {
        if let Some(budget) = std::env::var("KARAC_MIR_AOT_COLD_INLINE_BUDGET")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
        {
            // SAFETY: the module is live and belongs only to this thread.
            let kept = unsafe {
                super::mir::inline_budget::cap_cold_inline_growth(module.as_mut_ptr(), budget)
            };
            crate::mir::lower::phase_time(&format!("cold inline budget, {kept} kept out"), &mut t);
        }
    }
    compile_module(&llcx, &module, obj, opt, true)
}

/// Compile a module `karac run` would hand the JIT as IR into one object
/// per codegen unit instead, each unit optimised with `passes` and emitted
/// on its own thread (B-2026-11-10-5). The JIT compiles a module on one
/// thread, so a large program waited on one core for what a build spreads
/// over all of them. The objects are emitted for the JIT's own target (the
/// host's CPU, and the code model a JIT gets), so loading them is what the
/// JIT would have produced from the same units.
///
/// `None` when the module is one unit, or carries the hot-swap table (whose
/// constructor the JIT runs from IR): the runner compiles its IR as before.
/// On `Some`, the caller owns the files, also when the run fails.
pub(crate) fn compile_jit_units(
    module: &Module<'_>,
    passes: Option<&str>,
    stem: &Path,
) -> Result<Option<Vec<std::path::PathBuf>>, String> {
    if module.get_global("karac_hotswap_table").is_some() {
        return Ok(None);
    }
    let Some(plan) = split::plan(module.as_mut_ptr()).filter(|p| p.units() > 1) else {
        return Ok(None);
    };
    let mut t = std::time::Instant::now();
    let units = plan.units();
    let (parts, compiled) = split::compile_parts(module.as_mut_ptr(), &plan, stem, &|m, part| {
        let tm = super::driver::create_target_machine()?;
        if let Some(passes) = passes {
            m.run_passes(passes, &tm, PassBuilderOptions::create())
                .map_err(|e| format!("{passes}: {}", e.to_string()))?;
        }
        // The runner lowers coroutines in the IR it parses
        // (`lljit::run_coro_passes`); an object has to arrive lowered.
        // SAFETY: the unit's module is live and this thread's alone.
        let coro = unsafe { super::coro_passes::coro_lowering_pipeline(m.as_mut_ptr()) };
        m.run_passes(coro, &tm, PassBuilderOptions::create())
            .map_err(|e| format!("{coro}: {}", e.to_string()))?;
        jit_target_machine()?
            .write_to_file(m, FileType::Object, part)
            .map_err(|e| format!("write {}: {}", part.display(), e.to_string()))
    });
    crate::mir::lower::phase_time(&format!("jit objects, {units} units"), &mut t);
    match compiled {
        Ok(()) => Ok(Some(parts)),
        Err(e) => {
            for p in &parts {
                let _ = std::fs::remove_file(p);
            }
            Err(e)
        }
    }
}

/// The target machine `LLJIT` builds for itself (`JITTargetMachineBuilder::
/// detectHost`): the host's triple, CPU and features, the default
/// relocation model, and the code model a JIT defaults to (large on
/// x86-64, as the JIT's memory is not placed near the process's symbols).
fn jit_target_machine() -> Result<TargetMachine, String> {
    use inkwell::targets::{CodeModel, RelocMode, Target};
    let triple = TargetMachine::get_default_triple();
    let target = Target::from_triple(&triple).map_err(|e| e.to_string())?;
    target
        .create_target_machine(
            &triple,
            &TargetMachine::get_host_cpu_name().to_string(),
            &TargetMachine::get_host_cpu_features().to_string(),
            inkwell::OptimizationLevel::Default,
            RelocMode::Default,
            CodeModel::JITDefault,
        )
        .ok_or_else(|| "could not create the JIT's target machine".to_string())
}

/// The entry of the in-order program a parallel build carries
/// ([`compile_dual_program_object`]).
const IN_ORDER_MAIN: &str = "karac.main.seq";

/// [`compile_program_object`] for a build that runs loops or statements as
/// tasks and carries the program as `KARAC_AUTO_PAR=0` builds it
/// (`Lowered::in_order`, lowered by `seq`): each is its own module,
/// optimised and emitted as its own build would be, and the objects are
/// merged. `karac.main` asks the pool once and, on one worker, where the
/// tasks only cost, runs the in-order program's. Its code is the in-order
/// build's, so it runs that build's instructions, which an in-order copy of
/// each function beside the tasks in one module did not (B-2026-10-28-1).
pub fn compile_dual_program_object(
    (program, tys): (&crate::mir::interp::Program, &crate::mir::TyInterner),
    seq: impl FnOnce() -> Result<crate::mir::lower::Lowered, String>,
    obj: &Path,
    opt: u8,
    keep_ll: Option<&Path>,
) -> Result<(), String> {
    let mut t = std::time::Instant::now();
    let llcx = Context::create();
    let module = super::mir::compile_mir_with(&llcx, "main", program, tys, &[])?;
    pick_by_pool(&llcx, &module)?;
    crate::mir::lower::phase_time("compile_mir", &mut t);
    if let Some(path) = keep_ll {
        let _ = std::fs::write(path, module.print_to_string().to_string());
    }
    let part = |tag: &str| {
        let mut p = obj.as_os_str().to_owned();
        p.push(format!(".{tag}.o"));
        std::path::PathBuf::from(p)
    };
    let parts = [part("par"), part("seq")];
    // The two modules share nothing, so the parallel one is optimised and
    // emitted, read back in a context of its own thread, while this one
    // lowers and builds the in-order program.
    let par_bitcode = split::bitcode(module.as_mut_ptr());
    drop(module);
    let built = std::thread::scope(|s| {
        let par = s.spawn(|| {
            let llcx = Context::create();
            let buf = MemoryBuffer::create_from_memory_range_copy(&par_bitcode, "par");
            let m = Module::parse_bitcode_from_buffer(&buf, &llcx)
                .map_err(|e| format!("read the parallel module: {}", e.to_string()))?;
            compile_module(&llcx, &m, &parts[0], opt, true)
        });
        let seq = seq().and_then(|seq| {
            let mut t = std::time::Instant::now();
            let llcx = Context::create();
            let module = super::mir::compile_mir_with(&llcx, "main", &seq.program, &seq.tys, &[])?;
            in_order_module(&module)?;
            crate::mir::lower::phase_time("compile_mir (in order)", &mut t);
            if let Some(path) = keep_ll {
                let mut seq_path = path.as_os_str().to_owned();
                seq_path.push(".seq.ll");
                let _ = std::fs::write(seq_path, module.print_to_string().to_string());
            }
            compile_module(&llcx, &module, &parts[1], opt, false)
        });
        let par = par
            .join()
            .unwrap_or_else(|_| Err("the parallel module's build panicked".to_string()));
        par.and(seq)
    })
    .and_then(|()| split::partial_link(obj, &parts));
    for p in &parts {
        let _ = std::fs::remove_file(p);
    }
    built
}

/// `karac.main` becomes `karac.main.par`, and a new `karac.main` runs it,
/// or [`IN_ORDER_MAIN`] when the pool has one worker (`karac_mir_pooled`).
fn pick_by_pool<'ctx>(llcx: &'ctx Context, module: &Module<'ctx>) -> Result<(), String> {
    let e = |e: inkwell::builder::BuilderError| e.to_string();
    let par = module
        .get_function("karac.main")
        .ok_or("no `karac.main` to pick the in-order program from")?;
    par.as_global_value().set_name("karac.main.par");
    par.set_linkage(inkwell::module::Linkage::Internal);
    let ty = par.get_type();
    let main = module.add_function("karac.main", ty, None);
    par.as_global_value()
        .as_pointer_value()
        .replace_all_uses_with(main.as_global_value().as_pointer_value());
    let seq = module.add_function(IN_ORDER_MAIN, ty, None);
    let pooled = module.get_function("karac_mir_pooled").unwrap_or_else(|| {
        module.add_function("karac_mir_pooled", llcx.i8_type().fn_type(&[], false), None)
    });
    let b = llcx.create_builder();
    let entry = llcx.append_basic_block(main, "entry");
    let alone = llcx.append_basic_block(main, "alone");
    let tasks = llcx.append_basic_block(main, "tasks");
    b.position_at_end(entry);
    let workers = b
        .build_call(pooled, &[], "pooled")
        .map_err(e)?
        .try_as_basic_value()
        .unwrap_basic()
        .into_int_value();
    let one = b
        .build_int_compare(
            inkwell::IntPredicate::EQ,
            workers,
            llcx.i8_type().const_zero(),
            "one",
        )
        .map_err(e)?;
    b.build_conditional_branch(one, alone, tasks).map_err(e)?;
    for (block, f) in [(alone, seq), (tasks, par)] {
        b.position_at_end(block);
        let call = b.build_call(f, &[], "").map_err(e)?;
        // The new `karac.main` has no debug-info subprogram, so the
        // program's own entry, which may, is not inlined into it.
        let noinline = inkwell::attributes::Attribute::get_named_enum_kind_id("noinline");
        call.add_attribute(
            inkwell::attributes::AttributeLoc::Function,
            llcx.create_enum_attribute(noinline, 0),
        );
        let r = call.try_as_basic_value().unwrap_basic();
        b.build_return(Some(&r)).map_err(e)?;
    }
    Ok(())
}

/// The in-order program's module, to link beside the parallel one: its
/// `karac.main` is [`IN_ORDER_MAIN`], the C `main` is the parallel
/// module's, and every other definition takes a `#seq` suffix (a nameless
/// one, a `seq#anon` name), so no name meets the parallel module's, nor
/// one a codegen unit shares (`split.rs`). A name changes nothing LLVM
/// does with a definition, so this module optimises as its own build.
fn in_order_module(module: &Module<'_>) -> Result<(), String> {
    if let Some(f) = module.get_function("main") {
        // SAFETY: nothing in the module refers to the C entry.
        unsafe { f.delete() };
    }
    let entry = module
        .get_function("karac.main")
        .ok_or("no `karac.main` in the in-order program")?;
    entry.as_global_value().set_name(IN_ORDER_MAIN);
    let mut anon = 0;
    let mut rename = |g: inkwell::values::GlobalValue<'_>| {
        let name = g.get_name().to_string_lossy().into_owned();
        // LLVM's own (`llvm.global_ctors`, `llvm.used`) mean what their
        // name says.
        if name.starts_with("llvm.") {
            return;
        }
        let to = if name.is_empty() {
            anon += 1;
            format!("seq#anon.{anon}")
        } else {
            format!("{name}#seq")
        };
        g.set_name(&to);
    };
    for f in module.get_functions() {
        if f != entry && f.count_basic_blocks() > 0 {
            rename(f.as_global_value());
        }
    }
    for g in module.get_globals() {
        if g.get_initializer().is_some() {
            rename(g);
        }
    }
    Ok(())
}

fn compile_module<'ctx>(
    llcx: &'ctx Context,
    module: &Module<'ctx>,
    obj: &Path,
    opt: u8,
    entry: bool,
) -> Result<(), String> {
    let mut t = std::time::Instant::now();
    let tm = super::driver::create_target_machine()?;
    module.set_triple(&tm.get_triple());
    module.set_data_layout(&tm.get_target_data().get_data_layout());

    // The runtime declares the spawn-site table `extern`. Legacy codegen
    // emits it; the MIR backend does not (the JIT runner fills it in at run
    // time), so a program gets an empty one: one, in the module with the
    // C `main`.
    if entry {
        let i32t = llcx.i32_type();
        empty_global(module, "KARAC_SPAWN_SITES_ENABLED", llcx.i8_type().into());
        empty_global(module, "KARAC_SPAWN_SITES_LEN", i32t.into());
        // `{ i32 id, ptr file_cstr, i32 line, i32 col, i32 worker_count, i32 reserved }`
        let ptr = llcx.ptr_type(AddressSpace::default());
        let entry = llcx.struct_type(
            &[
                i32t.into(),
                ptr.into(),
                i32t.into(),
                i32t.into(),
                i32t.into(),
                i32t.into(),
            ],
            false,
        );
        empty_global(module, "KARAC_SPAWN_SITES", entry.into());
    }

    // A program that runs tasks frees through the runtime's per-thread
    // lists (`route_heap`), decided once for all its units.
    let heap = module.get_function("karac_mir_task_spawn").is_some()
        && tm
            .get_triple()
            .as_str()
            .to_string_lossy()
            .contains("-linux-gnu");

    // The hot-swap table and its constructor stay in one unit.
    let hot_swap = module.get_global("karac_hotswap_table").is_some();
    if let Some(plan) = split::plan(module.as_mut_ptr()).filter(|_| !hot_swap) {
        crate::mir::lower::phase_time("plan codegen units", &mut t);
        let units = plan.units();
        let r = split::compile_units(module.as_mut_ptr(), &plan, obj, &|m, part| {
            optimize_and_emit(m, part, opt, &super::driver::create_target_machine()?, heap)
        });
        crate::mir::lower::phase_time(&format!("opt + emission, {units} units"), &mut t);
        return r;
    }
    optimize_and_emit_timed(module, obj, opt, &tm, heap)
}

fn optimize_and_emit_timed(
    module: &Module<'_>,
    obj: &Path,
    opt: u8,
    tm: &TargetMachine,
    heap: bool,
) -> Result<(), String> {
    let mut t = std::time::Instant::now();
    run_passes(module, opt, tm)?;
    if heap {
        route_heap(module);
    }
    crate::mir::lower::phase_time("opt passes", &mut t);
    let r = emit(module, obj, tm);
    crate::mir::lower::phase_time("object emission", &mut t);
    r
}

fn optimize_and_emit(
    module: &Module<'_>,
    obj: &Path,
    opt: u8,
    tm: &TargetMachine,
    heap: bool,
) -> Result<(), String> {
    run_passes(module, opt, tm)?;
    if heap {
        route_heap(module);
    }
    emit(module, obj, tm)
}

/// Points the module's calls of `malloc` and `free` at the runtime's
/// `karac_malloc` and `karac_free`, which keep small chunks on per-thread
/// lists once the pool runs more than one thread: past glibc's own short
/// per-thread cache, its `free` then takes a lock, and grain_intake's
/// 140,000 frees cost it about a millisecond at four workers
/// (B-2026-10-28-15). After the passes, which know the C names.
fn route_heap(module: &Module<'_>) {
    for (libc, ours) in [("malloc", "karac_malloc"), ("free", "karac_free")] {
        if let Some(f) = module.get_function(libc) {
            f.as_global_value().set_name(ours);
        }
    }
}

/// LLVM's full-unroll threshold, set once per process before any pipeline
/// runs: O3's 300 rather than O2's 150, the rest of the pipeline staying
/// O2. Kata 139's 24-trip window loop with its inner loop is fully
/// unrolled only at 300, and ran 1.18x legacy's instructions without it
/// (0.91x with). Over the 707 frozen-set programs it costs 0.7% of build
/// time and 0.15% of stripped size (B-2026-11-01-36).
/// `KARAC_MIR_UNROLL_THRESHOLD=<n>` sets another; 150 is LLVM's O2 value.
///
/// SimplifyCFG's two-entry phi folding threshold is 6 rather than 4, so a
/// short-circuit `n > 0 and <test>` whose test became a `ctpop` (costed
/// above a plain `and` on aarch64) still folds into one branch-free
/// condition. At 4, kata 342's loop kept `n > 0` as its own branch on
/// arm64, a second data-dependent branch per element that legacy's loop
/// does not have (B-2026-11-04-37); x86 already branches three times in
/// both. Over the 707 frozen-set programs on x86, 29 build differently,
/// 0.969x geomean, best 0.68x (kata 229), worst 1.05x.
/// `KARAC_MIR_PHI_FOLD_THRESHOLD=<n>` sets another; 4 is LLVM's.
///
/// A switch becomes a jump table only from 5 cases, not LLVM's 4 (GCC's
/// x86 floor; aarch64 keeps its own). LLVM 22 proves `(state / 1024) % 4`
/// is in [0, 3], so kata 155's `if op == 0 .. else if op == 1 .. else if
/// op == 2 .. else` is a four-case switch with an unreachable default,
/// and its one indirect jump on random data cost 690 ms against legacy's
/// 233; at 5 it compares, 237 ms (B-2026-11-05-27). Over the 707
/// frozen-set programs on x86, 127 build differently, 0.979x geomean,
/// worst about 1.1x (kata 394, 6, 224) where a jump table over predictable
/// text beat the compares. `KARAC_MIR_JUMP_TABLE_MIN=<n>` sets another.
///
/// `KARAC_MIR_ALIGN_BRANCHES=1` also keeps x86 jumps from crossing or
/// ending on a 32-byte line (clang's `-mbranches-within-32B-boundaries`:
/// the assembler pads, nothing else changes). It is off by default
/// because what it buys depends on the host, not the program
/// (B-2026-11-05-33). On a Cascade Lake Xeon whose microcode carries
/// the SKX102 fix, a line holding such a jump loses its decoded-uop
/// cache: kata 661 ran 0.49 s, 0.32 s aligned, and the 707 frozen-set
/// programs 0.914x geomean. Later on the same container, the same
/// unaligned binary of 661 ran 0.27 s and alignment bought nothing,
/// 0.985x geomean, while kata 207's queue loop ran 2.3x slower aligned.
///
/// Loops are unswitched on a condition they never change even when that
/// takes a second copy of the loop (`-enable-nontrivial-unswitch`, which
/// LLVM's pipeline turns on only at O3; rustc's O2 does it too). Kata
/// 492's `while area % width != 0` otherwise tests `area == i64.MIN` on
/// every step (4.02G against 3.45G instructions), and kata 277's
/// verification loop keeps asking `knows(cand, j)` after `cand` is the
/// planted celebrity (3.19G against 1.08G; B-2026-11-08-3).
/// `KARAC_MIR_UNSWITCH=0` leaves it to LLVM's level.
///
/// A function the builder hints inline (a short MIR body) is inlined up to
/// a cost of 350 rather than LLVM's 325. A small function around a table
/// lookup, such as kata 220's `near_value(m, b, ..)` over `m.get(b)`, costs
/// just over 325 with its inline probe. Kept out of line, each call paid a
/// prologue and hashed a key that its caller then hashed again for
/// `insert(b, ..)`. Inlined, the two hashes are one: kata 220 ran 14.01G
/// instructions, 11.72G at 350 (Rust's twin: 9.16G). Over the 1,196 kata
/// bench programs on x86, 13 build differently at 350, every output is
/// unchanged, instructions fall by up to 0.78x (kata 772) and rise by at
/// most 1.007x (kata 778), with size and build time flat. At 500, kata
/// 505's search loop took a library call inline and ran 1.16x the
/// instructions (B-2026-11-17-124). `KARAC_MIR_INLINEHINT_THRESHOLD=<n>`
/// sets another; 325 is LLVM's.
fn unroll_threshold() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let n = std::env::var("KARAC_MIR_UNROLL_THRESHOLD")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(300);
        let mut args = vec![
            std::ffi::CString::new("karac").unwrap_or_default(),
            std::ffi::CString::new(format!("-unroll-threshold={n}")).unwrap_or_default(),
        ];
        if std::env::var("KARAC_MIR_ALIGN_BRANCHES").as_deref() == Ok("1") {
            args.push(
                std::ffi::CString::new("-x86-branches-within-32B-boundaries").unwrap_or_default(),
            );
        }
        if std::env::var("KARAC_MIR_UNSWITCH").as_deref() != Ok("0") {
            args.push(std::ffi::CString::new("-enable-nontrivial-unswitch").unwrap_or_default());
            if let Ok(t) = std::env::var("KARAC_MIR_UNSWITCH_THRESHOLD") {
                args.push(
                    std::ffi::CString::new(format!("-unswitch-threshold={t}")).unwrap_or_default(),
                );
            }
        }
        let table = std::env::var("KARAC_MIR_JUMP_TABLE_MIN")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(5);
        args.push(
            std::ffi::CString::new(format!("-min-jump-table-entries={table}")).unwrap_or_default(),
        );
        let fold = std::env::var("KARAC_MIR_PHI_FOLD_THRESHOLD")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(6);
        args.push(
            std::ffi::CString::new(format!("-two-entry-phi-node-folding-threshold={fold}"))
                .unwrap_or_default(),
        );
        // LLVM 23 vectorizes a loop with an early exit, such as
        // `while (c + 1) * (c + 1) <= sum { c += 1; }`, which almost always
        // exits at once, and its vector setup and four-lane body
        // then run on every entry: kata 1925's corrected root took 4.9 s
        // against 0.5 s with the pass off. Off, none of the 14 spot-check
        // benches moves past noise and 1 two-sum runs 0.92x. On again with
        // `KARAC_MIR_EARLY_EXIT_VEC=1`.
        if std::env::var("KARAC_MIR_EARLY_EXIT_VEC").as_deref() != Ok("1") {
            args.push(
                std::ffi::CString::new("-enable-early-exit-vectorization=false")
                    .unwrap_or_default(),
            );
        }
        let hint = std::env::var("KARAC_MIR_INLINEHINT_THRESHOLD")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(350);
        args.push(
            std::ffi::CString::new(format!("-inlinehint-threshold={hint}")).unwrap_or_default(),
        );
        // `KARAC_LLVM_ARGS` forwards raw LLVM `cl::opt` flags, as clang's
        // `-mllvm` does, after the defaults above so that one of them can be
        // overridden (`KARAC_LLVM_ARGS=-align-all-functions=8`). The legacy
        // backend read it; the v2 one dropped it, so a measurement taken with
        // it measured the default (B-2026-11-21-17).
        if let Ok(extra) = std::env::var("KARAC_LLVM_ARGS") {
            for flag in extra.split_whitespace() {
                args.push(std::ffi::CString::new(flag).unwrap_or_default());
            }
        }
        let argv: Vec<*const std::ffi::c_char> = args.iter().map(|a| a.as_ptr()).collect();
        // SAFETY: NUL-terminated strings that outlive the call; LLVM
        // copies what it keeps.
        unsafe {
            llvm_sys::support::LLVMParseCommandLineOptions(
                argv.len() as i32,
                argv.as_ptr(),
                std::ptr::null(),
            )
        };
    });
}

/// Splits a self-call whose argument a predecessor's branch decides
/// (`visit(-1)` on the arm where a child index is -1) into one call per
/// arm, so the constant one folds once inlined: `default<O2>` has no
/// call-site splitting. Only self-calls are split; any other call is held
/// with `noduplicate` while the passes run (splitting those duplicated
/// small leaf calls into loops and cost kata 277 1.7x the instructions).
/// The clean-up before the split turns the `i1` switches codegen writes
/// into the compares it reads (kata 404, B-2026-11-09-22).
fn split_self_calls(module: &Module<'_>, tm: &TargetMachine) -> Result<(), String> {
    use inkwell::attributes::{Attribute, AttributeLoc};
    use inkwell::values::{CallSiteValue, FunctionValue, InstructionOpcode};
    fn calls<'c>(f: FunctionValue<'c>) -> Vec<CallSiteValue<'c>> {
        let mut out = Vec::new();
        for bb in f.get_basic_blocks() {
            let mut at = bb.get_first_instruction();
            while let Some(i) = at {
                at = i.get_next_instruction();
                if i.get_opcode() == InstructionOpcode::Call {
                    if let Ok(call) = CallSiteValue::try_from(i) {
                        out.push(call);
                    }
                }
            }
        }
        out
    }
    let ctx = module.get_context();
    let nodup = Attribute::get_named_enum_kind_id("noduplicate");
    let mut any_self = false;
    for f in module.get_functions() {
        for call in calls(f) {
            if call.get_called_fn_value() == Some(f) {
                any_self = true;
            } else {
                call.add_attribute(AttributeLoc::Function, ctx.create_enum_attribute(nodup, 0));
            }
        }
    }
    let r = if any_self {
        let passes = "function(sroa,early-cse<memssa>,instcombine<no-verify-fixpoint>,\
                      jump-threading,simplifycfg<no-speculate-blocks>,\
                      instcombine<no-verify-fixpoint>,callsite-splitting)";
        module
            .run_passes(passes, tm, PassBuilderOptions::create())
            .map_err(|e| format!("{passes}: {}", e.to_string()))
    } else {
        Ok(())
    };
    // Walked again: the passes delete calls and make new ones. Codegen
    // writes no `noduplicate` of its own.
    for f in module.get_functions() {
        for call in calls(f) {
            call.remove_enum_attribute(AttributeLoc::Function, nodup);
        }
    }
    r
}

/// The extra propagation is meant for a length used throughout a long
/// recurrence, not an unrelated length read once at the end. Recognize
/// the direct SSA use or the codegen's scalar store and one slot copy;
/// this is a bounded profitability test, not a MIR correctness proof.
fn repeatedly_used_length(i: inkwell::values::InstructionValue<'_>) -> bool {
    use inkwell::values::InstructionOpcode::{Load, Store};
    use inkwell::values::{
        AnyValueEnum::InstructionValue as User, BasicValue, BasicValueEnum, CallSiteValue,
        PointerValue,
    };

    const MANY: usize = 64;
    let uses = || std::iter::successors(i.get_first_use(), |u| u.get_next_use());
    if uses().take(MANY).count() == MANY {
        return true;
    }
    let loads_many = |p: PointerValue<'_>| {
        std::iter::successors(p.get_first_use(), |u| u.get_next_use())
            .filter(|u| {
                matches!(u.get_user(),
                inkwell::values::AnyValueEnum::IntValue(v)
                    if v.get_type().get_bit_width() == 64
                        && v.as_instruction_value().is_some_and(|i| i.get_opcode() == Load))
            })
            .take(MANY)
            .count()
            == MANY
    };
    for user in uses().take(16).map(|u| u.get_user()) {
        let User(store) = user else { continue };
        if store.get_opcode() != Store {
            continue;
        }
        let Some(BasicValueEnum::PointerValue(slot)) = store.get_operand(1).and_then(|o| o.value())
        else {
            continue;
        };
        if loads_many(slot) {
            return true;
        }
        for user in std::iter::successors(slot.get_first_use(), |u| u.get_next_use())
            .take(16)
            .map(|u| u.get_user())
        {
            let User(copy) = user else { continue };
            let Ok(call) = CallSiteValue::try_from(copy) else {
                continue;
            };
            let Some(f) = call.get_called_fn_value() else {
                continue;
            };
            let name = f.get_name().to_bytes();
            if !(name.starts_with(b"llvm.memcpy.") || name.starts_with(b"llvm.memmove."))
                || copy.get_operand(1).and_then(|o| o.value()) != Some(slot.into())
                || !matches!(copy.get_operand(2).and_then(|o| o.value()),
                    Some(BasicValueEnum::IntValue(n)) if n.get_zero_extended_constant() == Some(8))
            {
                continue;
            }
            if copy
                .get_operand(0)
                .and_then(|o| o.value())
                .is_some_and(|v| matches!(v, BasicValueEnum::PointerValue(dst) if loads_many(dst)))
            {
                return true;
            }
        }
    }
    false
}

/// A long, branchy remainder recurrence can make LLVM 23 InstCombine sink
/// the same instructions through successor blocks repeatedly, requeuing their
/// operands each time (B-2026-12-04-26). Only look inside very large functions
/// and require many remainder instructions in one body; a large module or a
/// large function without the arithmetic pattern keeps the regular pipeline.
fn large_remainder_body(module: &Module<'_>) -> Option<bool> {
    use inkwell::values::BasicMetadataValueEnum::IntValue;
    use inkwell::values::InstructionOpcode::{Load, SRem, URem};

    const MIN_BLOCKS: u32 = 8192;
    const MIN_REMAINDERS: usize = 256;
    let range_kind = module.get_context().get_kind_id("range");
    let mut found = false;
    for f in module
        .get_functions()
        .filter(|f| f.count_basic_blocks() >= MIN_BLOCKS)
    {
        let instructions = || {
            f.get_basic_blocks()
                .into_iter()
                .flat_map(|block| block.get_instructions())
        };
        let rems = instructions()
            .filter(|i| matches!(i.get_opcode(), SRem | URem))
            .take(MIN_REMAINDERS)
            .count();
        if rems != MIN_REMAINDERS {
            continue;
        }
        found = true;
        // The narrower [0, end) range of a sized Vec's length can remove
        // control-flow around checked arithmetic. Do not add more passes to
        // an unrelated recurrence, or scan its loads for range metadata.
        let sized_length = instructions().filter(|i| i.get_opcode() == Load).any(|i| {
            let Some(ops) = i.get_metadata(range_kind).and_then(|m| m.get_node_values()) else {
                return false;
            };
            let [IntValue(lo), IntValue(hi)] = ops.as_slice() else {
                return false;
            };
            lo.get_type().get_bit_width() == 64
                && hi.get_type().get_bit_width() == 64
                && lo.get_zero_extended_constant() == Some(0)
                && hi
                    .get_zero_extended_constant()
                    .is_some_and(|n| n <= (1u64 << 62))
                && repeatedly_used_length(i)
        });
        if sized_length {
            return Some(true);
        }
    }
    found.then_some(false)
}

fn run_passes(module: &Module<'_>, opt: u8, tm: &TargetMachine) -> Result<(), String> {
    unroll_threshold();
    if opt > 0 {
        let remainder =
            if opt == 2 && !crate::target::active_target_is_wasm() && !super::read_debug_info_env()
            {
                large_remainder_body(module)
            } else {
                None
            };
        let mut passes = match remainder {
            Some(true) if std::env::var("KARAC_MIR_LARGE_REMAINDER_SCCP").as_deref() != Ok("0") => {
                // After sinking, simplify the branches proved by the length
                // range, then propagate the recurrence in one pass instead
                // of repeatedly rediscovering its constants in InstCombine.
                "ipsccp,function(mem2reg,sink,simplifycfg),ipsccp,default<O2>".to_owned()
            }
            Some(_) => {
                // Expose the recurrence before LLVM's first costly combine;
                // SinkPass can move it in order. Keep the default pipeline
                // and leave InstCombine's own sinking enabled.
                "ipsccp,function(mem2reg,sink),default<O2>".to_owned()
            }
            None => format!("default<O{}>", opt.min(3)),
        };
        // Every argument is passed by pointer; `default<O2>` has no
        // argument promotion, which turns the read-only scalar ones of
        // internal functions back into registers (their pointers are
        // `noalias`, `mod.rs`), so it runs after, with the cleanup it
        // leaves for.
        if opt >= 2 && super::mir::noalias_flag() {
            passes.push_str(
                ",cgscc(argpromotion),function(sroa,instcombine<no-verify-fixpoint>,simplifycfg)",
            );
            // Promoting once before `default<O2>` as well lets its inliner
            // and loop passes see scalar parameters rather than pointers: a
            // small function reached through a self-call (which the inliner
            // costs as its pointer-heavy form) is inlined and its loads
            // hoisted. `KARAC_MIR_EARLY_PROMOTE=0` leaves it out.
            if std::env::var("KARAC_MIR_EARLY_PROMOTE").as_deref() != Ok("0") {
                split_self_calls(module, tm)?;
                passes = format!(
                    "function(sroa,instcombine<no-verify-fixpoint>),cgscc(argpromotion),{passes}"
                );
            }
        }
        // A binary search's midpoint facts (`mir::midpoint`) meet its
        // `nums[mid]` check only once the search is inlined, after the
        // pipeline's own range passes: a second run folds it (kata 153).
        // Only a module that stated one pays for it.
        // `KARAC_MIR_MIDPOINT_REOPT=0` runs the pipeline once.
        if module.get_global_metadata_size(super::mir::MIDPOINT_MARK) > 0
            && std::env::var("KARAC_MIR_MIDPOINT_REOPT").as_deref() != Ok("0")
        {
            passes = format!("{passes},default<O{}>", opt.min(3));
        }
        module
            .run_passes(&passes, tm, PassBuilderOptions::create())
            .map_err(|e| format!("{passes}: {}", e.to_string()))?;
        // SAFETY: the module is live for the call.
        unsafe { walk_carry::carry_walks(module.as_mut_ptr()) };
        // In a loop that may write, a walk asks for its words on every
        // step: in line, that is the header's loads, not a call.
        if let Some(f) = module.get_function(WALK_WORDS) {
            let kind = |name| inkwell::attributes::Attribute::get_named_enum_kind_id(name);
            let fun = inkwell::attributes::AttributeLoc::Function;
            f.remove_enum_attribute(fun, kind("noinline"));
            f.add_attribute(
                fun,
                module
                    .get_context()
                    .create_enum_attribute(kind("alwaysinline"), 0),
            );
            module
                .run_passes("always-inline", tm, PassBuilderOptions::create())
                .map_err(|e| format!("always-inline: {}", e.to_string()))?;
        }
        // SAFETY: the module is live for the calls.
        unsafe {
            carry_store::carry_stores(module.as_mut_ptr());
            select_branch::mark_index_steps(module.as_mut_ptr());
            overflow_flag::flag_steps(module.as_mut_ptr());
        }
    }
    Ok(())
}

fn emit(module: &Module<'_>, obj: &Path, tm: &TargetMachine) -> Result<(), String> {
    tm.write_to_file(module, FileType::Object, obj)
        .map_err(|e| format!("write {}: {}", obj.display(), e.to_string()))
}

/// Define `name` as a zero constant of `ty`, unless the module already has it.
fn empty_global<'ctx>(module: &Module<'ctx>, name: &str, ty: BasicTypeEnum<'ctx>) {
    if module.get_global(name).is_none() {
        let g = module.add_global(ty, Some(AddressSpace::default()), name);
        g.set_initializer(&ty.const_zero());
        g.set_constant(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    #[test]
    fn remainder_length_guard_requires_repeated_reads() {
        let mut ir =
            String::from("declare void @llvm.memmove.p0.p0.i64(ptr, ptr, i64, i1 immarg)\n");
        for (name, count) in [("many", 64), ("once", 1)] {
            writeln!(
                ir,
                "define void @{name}(ptr %p) {{\nentry:\n %src = alloca i64\n %dst = alloca i64\n %len = load i64, ptr %p\n store i64 %len, ptr %src\n call void @llvm.memmove.p0.p0.i64(ptr %dst, ptr %src, i64 8, i1 false)"
            )
            .unwrap();
            for n in 0..count {
                writeln!(ir, " %read{n} = load i64, ptr %dst").unwrap();
            }
            ir.push_str(" ret void\n}\n");
        }
        let llcx = Context::create();
        let buf = MemoryBuffer::create_from_memory_range_copy(ir.as_bytes(), "guard");
        let module = llcx.create_module_from_ir(buf).unwrap();
        for (name, expected) in [("many", true), ("once", false)] {
            let len = module
                .get_function(name)
                .unwrap()
                .get_basic_blocks()
                .into_iter()
                .flat_map(|b| b.get_instructions())
                .find(|i| i.get_name().is_some_and(|n| n.to_bytes() == b"len"))
                .unwrap();
            assert_eq!(repeatedly_used_length(len), expected, "{name}");
        }
    }
}
