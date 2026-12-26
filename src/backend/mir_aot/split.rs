//! Parallel code generation for a large program (M2 compile time).
//!
//! LLVM optimises and emits a module on one thread, and a program whose IR
//! is megabytes spends seconds there. [`plan`] cuts the module into units,
//! [`compile_units`] optimises and emits each unit on its own thread, and the
//! objects are merged by a partial link (`cc -r`), so the caller still links
//! one object.
//!
//! Each unit is a copy of the whole module that keeps some of the bodies:
//!
//! - an internal function that is small or `alwaysinline` (the `.ptr`
//!   wrappers), and an internal constant, is copied into every unit that
//!   reaches it, so inlining across the cut is what it was;
//! - every other definition is owned by one unit. A function called from one
//!   place goes with its caller, and the groups are balanced by size;
//! - a definition another unit reaches becomes a hidden external symbol, so
//!   the internal functions nothing else reaches keep the interprocedural
//!   passes (argument promotion) that need internal linkage.
//!
//! `KARAC_MIR_CODEGEN_UNITS=<n>` sets the number of units; `1` turns the
//! split off. A unit is weighed by an estimate of what it costs the
//! optimiser, which grows faster than its size, and every unit of a build
//! (a parallel build has two modules) waits for a free core, the costliest
//! first; `KARAC_MIR_UNIT_SCHEDULE=0` turns both off.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::{LLVMLinkage, LLVMTypeKind, LLVMVisibility};

/// Instructions below which a module is one unit, and per further unit.
const MIN_UNIT_INSTS: usize = 15_000;
/// An internal function at most this many instructions long is copied.
const COPY_MAX_INSTS: usize = 40;
/// At most this many units, whatever the machine.
const MAX_UNITS: usize = 8;
/// The size at which a function's cost to the optimiser counts double.
const QUADRATIC_INSTS: usize = 20_000;

/// How a module is cut: which definitions each unit keeps.
pub(super) struct Plan {
    /// For each unit, a flag per definition (in [`definitions`] order).
    keep: Vec<Vec<bool>>,
    /// The definitions' names, to check a copy lines up with the plan.
    names: Vec<String>,
    /// Each unit's estimated cost, which orders their compilation.
    cost: Vec<usize>,
}

impl Plan {
    pub(super) fn units(&self) -> usize {
        self.keep.len()
    }
}

/// Whether units are weighed by their cost and share the machine's cores
/// across modules, costliest first (`Cores`); `KARAC_MIR_UNIT_SCHEDULE=0`
/// weighs them by size and runs each module's at once.
fn scheduled() -> bool {
    std::env::var("KARAC_MIR_UNIT_SCHEDULE").as_deref() != Ok("0")
}

/// The number of units the environment asks for, if it says.
fn requested_units() -> Option<usize> {
    std::env::var("KARAC_MIR_CODEGEN_UNITS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|n| n.max(1))
}

/// Choose the normal unit budget, except for a single huge native body
/// with too little independent work to justify even one further unit. Each
/// unit would still parse a copy of that whole body just to discard it
/// (B-2026-12-04-26). Only apply this once the body itself reaches the
/// ordinary maximum-unit budget; smaller and more balanced modules keep
/// the usual split.
fn automatic_units(total: usize, largest: usize, threads: usize, native: bool) -> usize {
    if native && largest >= MAX_UNITS * MIN_UNIT_INSTS && total - largest < MIN_UNIT_INSTS {
        return 1;
    }
    (total / MIN_UNIT_INSTS).min(threads).min(MAX_UNITS)
}

/// Every function and global the module defines, functions first, in module
/// order (which a bitcode round trip keeps).
unsafe fn definitions(m: LLVMModuleRef) -> Vec<LLVMValueRef> {
    let mut out = Vec::new();
    let mut f = LLVMGetFirstFunction(m);
    while !f.is_null() {
        if LLVMIsDeclaration(f) == 0 {
            out.push(f);
        }
        f = LLVMGetNextFunction(f);
    }
    let mut g = LLVMGetFirstGlobal(m);
    while !g.is_null() {
        if LLVMIsDeclaration(g) == 0 {
            out.push(g);
        }
        g = LLVMGetNextGlobal(g);
    }
    out
}

unsafe fn name_of(v: LLVMValueRef) -> String {
    let mut len = 0usize;
    let p = LLVMGetValueName2(v, &mut len);
    if p.is_null() {
        return String::new();
    }
    String::from_utf8_lossy(std::slice::from_raw_parts(p as *const u8, len)).into_owned()
}

unsafe fn is_internal(v: LLVMValueRef) -> bool {
    matches!(
        LLVMGetLinkage(v),
        LLVMLinkage::LLVMInternalLinkage | LLVMLinkage::LLVMPrivateLinkage
    )
}

unsafe fn has_fn_attr(f: LLVMValueRef, name: &str) -> bool {
    let kind = LLVMGetEnumAttributeKindForName(name.as_ptr() as *const _, name.len());
    kind != 0
        && !LLVMGetEnumAttributeAtIndex(f, llvm_sys::LLVMAttributeFunctionIndex, kind).is_null()
}

/// The definitions `v` names, through constant expressions.
unsafe fn collect_refs(
    v: LLVMValueRef,
    index: &HashMap<LLVMValueRef, usize>,
    seen: &mut HashSet<LLVMValueRef>,
    out: &mut Vec<usize>,
) {
    if !LLVMIsAGlobalValue(v).is_null() {
        if let Some(&i) = index.get(&v) {
            out.push(i);
        }
        return;
    }
    if LLVMIsAConstant(v).is_null() || !seen.insert(v) {
        return;
    }
    for k in 0..LLVMGetNumOperands(v) {
        collect_refs(LLVMGetOperand(v, k as u32), index, seen, out);
    }
}

/// Cut `m` into units, or `None` when it is better compiled whole. Names any
/// definition a unit shares and promotes it to a hidden external symbol, so
/// it is called after the module is complete and before it is copied.
pub(super) fn plan(m: LLVMModuleRef) -> Option<Plan> {
    let requested = requested_units();
    if requested == Some(1)
        || !cfg!(unix)
        || !matches!(crate::target::active_target(), "native" | "wasm_wasi")
        || crate::target::cross_triple().is_some()
        || std::env::var("KARAC_DEBUG_INFO").as_deref() == Ok("1")
    {
        return None;
    }
    unsafe {
        if !LLVMGetFirstGlobalAlias(m).is_null() || !LLVMGetFirstGlobalIFunc(m).is_null() {
            return None;
        }
        let defs = definitions(m);
        let index: HashMap<LLVMValueRef, usize> =
            defs.iter().enumerate().map(|(i, &v)| (v, i)).collect();
        let n = defs.len();
        let mut is_fn = vec![false; n];
        let mut size = vec![0usize; n];
        let mut refs: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, &v) in defs.iter().enumerate() {
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            if !LLVMIsAFunction(v).is_null() {
                is_fn[i] = true;
                let mut bb = LLVMGetFirstBasicBlock(v);
                while !bb.is_null() {
                    let mut ins = LLVMGetFirstInstruction(bb);
                    while !ins.is_null() {
                        size[i] += 1;
                        for k in 0..LLVMGetNumOperands(ins) {
                            collect_refs(
                                LLVMGetOperand(ins, k as u32),
                                &index,
                                &mut seen,
                                &mut out,
                            );
                        }
                        ins = LLVMGetNextInstruction(ins);
                    }
                    bb = LLVMGetNextBasicBlock(bb);
                }
            } else {
                let init = LLVMGetInitializer(v);
                if !init.is_null() {
                    collect_refs(init, &index, &mut seen, &mut out);
                }
            }
            out.sort_unstable();
            out.dedup();
            out.retain(|&j| j != i);
            refs[i] = out;
        }
        let total: usize = size.iter().sum();
        let threads = std::thread::available_parallelism().map_or(1, |p| p.get());
        let units = requested
            .unwrap_or_else(|| {
                automatic_units(
                    total,
                    size.iter().copied().max().unwrap_or(0),
                    threads,
                    crate::target::active_target() == "native",
                )
            })
            .min(MAX_UNITS);
        if std::env::var("KARAC_MIR_TIME").as_deref() == Ok("1") {
            eprintln!("[mir-time] codegen units: {units} for {total} instructions");
        }
        if units <= 1 {
            return None;
        }

        // Copied into each unit that reaches it, or owned by one.
        let copied: Vec<bool> = (0..n)
            .map(|i| {
                let v = defs[i];
                if !is_internal(v) {
                    false
                } else if is_fn[i] {
                    !has_fn_attr(v, "noinline")
                        && (size[i] <= COPY_MAX_INSTS || has_fn_attr(v, "alwaysinline"))
                } else {
                    LLVMIsGlobalConstant(v) != 0
                }
            })
            .collect();

        // What each owned function reaches through copies: the definitions
        // it calls once the copies are inlined.
        let owned_fns: Vec<usize> = (0..n).filter(|&i| is_fn[i] && !copied[i]).collect();
        let reach = |roots: &[usize]| -> (Vec<usize>, Vec<usize>) {
            // (copies reached, owned definitions reached)
            let mut seen = vec![false; n];
            let mut stack: Vec<usize> = roots.to_vec();
            let (mut copies, mut owned) = (Vec::new(), Vec::new());
            for &r in roots {
                seen[r] = true;
            }
            while let Some(i) = stack.pop() {
                for &j in &refs[i] {
                    if seen[j] {
                        continue;
                    }
                    seen[j] = true;
                    if copied[j] {
                        copies.push(j);
                        stack.push(j);
                    } else {
                        owned.push(j);
                    }
                }
            }
            (copies, owned)
        };

        // Group a function called from one place with its caller, smallest
        // first, while the group stays under a share of a unit.
        let mut callers: Vec<Vec<usize>> = vec![Vec::new(); n];
        for &f in &owned_fns {
            for g in reach(&[f]).1 {
                if is_fn[g] {
                    callers[g].push(f);
                }
            }
        }
        let mut parent: Vec<usize> = (0..n).collect();
        fn find(parent: &mut [usize], mut i: usize) -> usize {
            while parent[i] != i {
                parent[i] = parent[parent[i]];
                i = parent[i];
            }
            i
        }
        let mut group_size = size.clone();
        let cap = total / units / 2;
        let mut by_size = owned_fns.clone();
        by_size.sort_by_key(|&i| (size[i], i));
        for &g in &by_size {
            if callers[g].len() != 1 || !is_internal(defs[g]) {
                continue;
            }
            let (a, b) = (find(&mut parent, g), find(&mut parent, callers[g][0]));
            if a != b && group_size[a] + group_size[b] <= cap {
                parent[a] = b;
                group_size[b] += group_size[a];
            }
        }
        let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
        for &f in &owned_fns {
            let r = find(&mut parent, f);
            groups.entry(r).or_default().push(f);
        }
        // A unit's cost grows faster than its instructions: one large
        // function (a coroutine's resume, a table builder) costs the
        // optimiser more per instruction than many small ones.
        let weighed = scheduled();
        let cost = |s: usize| {
            if weighed {
                s + s * s / QUADRATIC_INSTS
            } else {
                s
            }
        };
        let mut groups: Vec<(usize, Vec<usize>)> = groups
            .into_values()
            .map(|fs| (fs.iter().map(|&f| cost(size[f])).sum(), fs))
            .collect();
        groups.sort_by(|a, b| b.0.cmp(&a.0).then(a.1[0].cmp(&b.1[0])));
        let mut owner = vec![usize::MAX; n];
        let mut load = vec![0usize; units];
        for (s, fs) in groups {
            let u = (0..units).min_by_key(|&u| (load[u], u)).unwrap();
            load[u] += s;
            for f in fs {
                owner[f] = u;
            }
        }
        // An owned global goes with the first unit that reaches it.
        let mut keep = vec![vec![false; n]; units];
        let mut reached_owned: Vec<Vec<usize>> = vec![Vec::new(); units];
        for u in 0..units {
            let roots: Vec<usize> = owned_fns
                .iter()
                .copied()
                .filter(|&f| owner[f] == u)
                .collect();
            let (copies, owned) = reach(&roots);
            for i in roots.into_iter().chain(copies) {
                keep[u][i] = true;
            }
            for &j in &owned {
                if owner[j] == usize::MAX {
                    owner[j] = u;
                }
            }
            reached_owned[u] = owned;
        }
        for i in 0..n {
            if !copied[i] && owner[i] == usize::MAX {
                owner[i] = 0;
            }
        }
        // Globals owned by a unit, and what their initializers reach.
        for u in 0..units {
            let roots: Vec<usize> = (0..n)
                .filter(|&i| !is_fn[i] && !copied[i] && owner[i] == u)
                .collect();
            let (copies, owned) = reach(&roots);
            for i in roots.into_iter().chain(copies) {
                keep[u][i] = true;
            }
            reached_owned[u].extend(owned);
        }
        // A definition another unit reaches is shared by name.
        for (u, reached) in reached_owned.iter().enumerate() {
            for &j in reached {
                if owner[j] != u && is_internal(defs[j]) {
                    let v = defs[j];
                    if name_of(v).is_empty() {
                        let name = format!("karac.cgu.{j}\0");
                        LLVMSetValueName2(v, name.as_ptr() as *const _, name.len() - 1);
                    }
                    LLVMSetLinkage(v, LLVMLinkage::LLVMExternalLinkage);
                    LLVMSetVisibility(v, LLVMVisibility::LLVMHiddenVisibility);
                }
            }
        }
        let names = defs.iter().map(|&v| name_of(v)).collect();
        Some(Plan {
            keep,
            names,
            cost: load,
        })
    }
}

/// Empty `f`'s body, leaving a declaration.
unsafe fn strip_body(f: LLVMValueRef) -> Result<(), String> {
    let mut all = Vec::new();
    let mut bb = LLVMGetFirstBasicBlock(f);
    while !bb.is_null() {
        let mut ins = LLVMGetFirstInstruction(bb);
        while !ins.is_null() {
            all.push(ins);
            ins = LLVMGetNextInstruction(ins);
        }
        bb = LLVMGetNextBasicBlock(bb);
    }
    // Uses go first (a token has no poison, but nothing a token is used by
    // is a phi, so erasing the unused instructions frees it).
    for &ins in &all {
        let ty = LLVMTypeOf(ins);
        let kind = LLVMGetTypeKind(ty);
        if kind != LLVMTypeKind::LLVMVoidTypeKind
            && kind != LLVMTypeKind::LLVMTokenTypeKind
            && !LLVMGetFirstUse(ins).is_null()
        {
            LLVMReplaceAllUsesWith(ins, LLVMGetPoison(ty));
        }
    }
    while !all.is_empty() {
        let before = all.len();
        all.retain(|&ins| {
            if LLVMGetFirstUse(ins).is_null() {
                LLVMInstructionEraseFromParent(ins);
                false
            } else {
                true
            }
        });
        if all.len() == before {
            return Err(format!("cannot empty {}", name_of(f)));
        }
    }
    loop {
        let bb = LLVMGetFirstBasicBlock(f);
        if bb.is_null() {
            break;
        }
        LLVMDeleteBasicBlock(bb);
    }
    Ok(())
}

/// Keep `unit`'s definitions in `m` (a copy of the planned module) and
/// declare or drop the rest.
unsafe fn cut(m: LLVMModuleRef, plan: &Plan, unit: usize) -> Result<(), String> {
    let defs = definitions(m);
    if defs.len() != plan.names.len()
        || defs.iter().zip(&plan.names).any(|(&v, n)| name_of(v) != *n)
    {
        return Err("a copy of the module does not line up with its plan".into());
    }
    let keep = &plan.keep[unit];
    for (i, &v) in defs.iter().enumerate() {
        if keep[i] {
            continue;
        }
        if !LLVMIsAFunction(v).is_null() {
            strip_body(v)?;
        } else if LLVMGetLinkage(v) != LLVMLinkage::LLVMAppendingLinkage {
            LLVMSetInitializer(v, std::ptr::null_mut());
        }
    }
    // What is left unshared is reached from nothing kept: drop it.
    for (i, &v) in defs.iter().enumerate() {
        if keep[i] || !(is_internal(v) || LLVMGetLinkage(v) == LLVMLinkage::LLVMAppendingLinkage) {
            continue;
        }
        if !LLVMGetFirstUse(v).is_null() {
            LLVMReplaceAllUsesWith(v, LLVMGetPoison(LLVMTypeOf(v)));
        }
        if !LLVMIsAFunction(v).is_null() {
            LLVMDeleteFunction(v);
        } else {
            LLVMDeleteGlobal(v);
        }
    }
    Ok(())
}

/// `module` as bitcode, to read back in a context of another thread.
pub(super) fn bitcode(module: LLVMModuleRef) -> Vec<u8> {
    // SAFETY: `module` is a live module; the buffer is copied out and freed.
    unsafe {
        let buf = llvm_sys::bit_writer::LLVMWriteBitcodeToMemoryBuffer(module);
        let bytes = std::slice::from_raw_parts(
            LLVMGetBufferStart(buf) as *const u8,
            LLVMGetBufferSize(buf),
        )
        .to_vec();
        LLVMDisposeMemoryBuffer(buf);
        // inkwell 0.11 hands LLVM the whole slice (0.9 wanted a NUL past
        // the data and dropped it); LLVM terminates its own copy.
        bytes
    }
}

/// Optimise and emit each unit of the planned `module` on its own thread,
/// then merge the objects into `obj`. `compile` is what one unit runs.
pub(super) fn compile_units(
    module: LLVMModuleRef,
    plan: &Plan,
    obj: &Path,
    compile: &(dyn Fn(&inkwell::module::Module<'_>, &Path) -> Result<(), String> + Sync),
) -> Result<(), String> {
    let (parts, compiled) = compile_parts(module, plan, obj, compile);
    let merged = compiled.and_then(|()| partial_link(obj, &parts));
    for p in &parts {
        let _ = std::fs::remove_file(p);
    }
    merged
}

/// [`compile_units`] without the merge: each unit's object is
/// `<stem>.cgu<n>.o`, and the paths come back whether or not every unit
/// compiled, so the caller can remove them either way. The JIT loads the
/// objects as they are (B-2026-11-10-5).
pub(super) fn compile_parts(
    module: LLVMModuleRef,
    plan: &Plan,
    obj: &Path,
    compile: &(dyn Fn(&inkwell::module::Module<'_>, &Path) -> Result<(), String> + Sync),
) -> (Vec<PathBuf>, Result<(), String>) {
    let bitcode = bitcode(module);
    let parts: Vec<PathBuf> = (0..plan.units())
        .map(|u| {
            let mut p = obj.as_os_str().to_owned();
            p.push(format!(".cgu{u}.o"));
            PathBuf::from(p)
        })
        .collect();
    // The costliest unit first, each waiting for a core (`Cores`).
    let mut order: Vec<usize> = (0..plan.units()).collect();
    order.sort_by_key(|&u| std::cmp::Reverse(plan.cost[u]));
    let results: Vec<Result<(), String>> = std::thread::scope(|s| {
        let handles: Vec<_> = order
            .iter()
            .map(|&u| {
                let (bitcode, part) = (&bitcode, &parts[u]);
                s.spawn(move || -> Result<(), String> {
                    let _core = scheduled().then(|| CORES.wait(plan.cost[u]));
                    let llcx = inkwell::context::Context::create();
                    let buf = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
                        bitcode, "unit",
                    );
                    let m = inkwell::module::Module::parse_bitcode_from_buffer(&buf, &llcx)
                        .map_err(|e| format!("read unit {u}: {}", e.to_string()))?;
                    unsafe { cut(m.as_mut_ptr(), plan, u)? };
                    let mut t = std::time::Instant::now();
                    let r = compile(&m, part);
                    crate::mir::lower::phase_time(
                        &format!("unit {u} of {}, cost {}", plan.units(), plan.cost[u]),
                        &mut t,
                    );
                    r
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err("a codegen unit panicked".into()))
            })
            .collect()
    });
    let compiled = results.into_iter().collect::<Result<(), String>>();
    (parts, compiled)
}

/// The cores codegen units share across every module a build compiles (a
/// parallel build compiles its in-order program beside it): a unit runs
/// once a core is free, the costliest waiting unit first, so the unit that
/// takes longest is not slowed by others sharing its core.
struct Cores {
    state: std::sync::Mutex<CoreState>,
    freed: std::sync::Condvar,
}

/// The cores in use, each waiting unit's cost and number, and the next
/// number.
struct CoreState {
    in_use: usize,
    waiting: Vec<(usize, u64)>,
    next: u64,
}

static CORES: Cores = Cores {
    state: std::sync::Mutex::new(CoreState {
        in_use: 0,
        waiting: Vec::new(),
        next: 0,
    }),
    freed: std::sync::Condvar::new(),
};

/// A core a unit holds while it runs.
struct Core;

impl Cores {
    fn lock(&self) -> std::sync::MutexGuard<'_, CoreState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A core for a unit of estimated cost `cost`, once one is free and no
    /// costlier unit waits.
    fn wait(&self, cost: usize) -> Core {
        let cores = std::thread::available_parallelism().map_or(1, |p| p.get());
        let mut s = self.lock();
        let me = (cost, s.next);
        s.next += 1;
        s.waiting.push(me);
        while s.in_use >= cores || s.waiting.iter().max() != Some(&me) {
            s = self.freed.wait(s).unwrap_or_else(|p| p.into_inner());
        }
        s.waiting.retain(|w| *w != me);
        s.in_use += 1;
        self.freed.notify_all();
        Core
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        CORES.lock().in_use -= 1;
        CORES.freed.notify_all();
    }
}

/// Merge the objects `parts` into the one object `obj` (`cc -r`).
pub(super) fn partial_link(obj: &Path, parts: &[PathBuf]) -> Result<(), String> {
    if crate::target::active_target_is_wasm() {
        // wasm-ld's own relocatable link: a wasm build is cut as a native
        // one is, so it no longer optimises and emits a large program on
        // one thread (B-2026-11-16-312).
        return crate::backend::driver::wasm_partial_link(obj, parts);
    }
    let out = std::process::Command::new("cc")
        .args(["-r", "-nostdlib", "-o"])
        .arg(obj)
        .args(parts)
        .output()
        .map_err(|e| format!("cc -r: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "cc -r: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

#[cfg(test)]
mod unit_budget_tests {
    use super::*;

    #[test]
    fn a_huge_native_body_with_little_other_work_stays_whole() {
        let huge = MAX_UNITS * MIN_UNIT_INSTS;
        assert_eq!(automatic_units(huge + 8, huge, 8, true), 1);
        assert_eq!(automatic_units(huge + MIN_UNIT_INSTS - 1, huge, 8, true), 1);
        assert_eq!(
            automatic_units(huge + MIN_UNIT_INSTS, huge, 8, true),
            MAX_UNITS
        );
    }

    #[test]
    fn balanced_smaller_and_wasm_modules_keep_the_normal_budget() {
        let huge = MAX_UNITS * MIN_UNIT_INSTS;
        assert_eq!(automatic_units(2 * huge, huge, 4, true), 4);
        assert_eq!(
            automatic_units(3 * MIN_UNIT_INSTS, 2 * MIN_UNIT_INSTS, 8, true),
            3
        );
        assert_eq!(automatic_units(huge + 8, huge, 8, false), MAX_UNITS);
    }
}
