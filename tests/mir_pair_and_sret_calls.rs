//! B-2026-11-04-39: a body whose result is a two-scalar tuple or struct
//! returns it in a register pair, and a body whose result is larger takes
//! a pointer to it first and keeps its parameters in registers, except
//! natural-layout integer records of three or four fields on AArch64 Linux
//! and Apple targets, where the internal return ABI can carry all fields. Either
//! result used to send the whole call through memory, so a `ref Vec`
//! parameter arrived as a pointer to a slot holding the reference (katas
//! 337 and 333's recursive walks). Each program prints what the MIR
//! interpreter prints, and the IR shows the signatures, and that the
//! runtime's vector growth is declared to keep no pointer (kata 343).
#![cfg(feature = "llvm")]

mod common;

use std::process::Command;

const SRC: &str = r#"
struct Node {
    val: i64,
    mut left: i64,
    mut right: i64,
}

struct Span {
    lo: i64,
    ok: bool,
}

struct Info {
    bst: bool,
    size: i64,
    lo: i64,
    hi: i64,
}

fn pair(nodes: ref Vec[Node], node: i64) -> (i64, i64) {
    if node == -1 {
        return (0, 0);
    }
    let (lr, ls) = pair(nodes, nodes[node].left);
    let (rr, rs) = pair(nodes, nodes[node].right);
    return (nodes[node].val + ls + rs, lr.max(ls) + rr.max(rs));
}

fn span(nodes: ref Vec[Node], node: i64) -> Span {
    if node == -1 {
        return Span { lo: 1000, ok: true };
    }
    let l = span(nodes, nodes[node].left);
    let r = span(nodes, nodes[node].right);
    return Span { lo: l.lo.min(r.lo).min(nodes[node].val), ok: l.ok and r.ok and nodes[node].val > 0 };
}

fn info(nodes: ref Vec[Node], node: i64, best: mut ref i64) -> Info {
    let val = nodes[node].val;
    let mut size = 1;
    let mut lo = val;
    let mut hi = val;
    let mut bst = true;
    if nodes[node].left != -1 {
        let l = info(nodes, nodes[node].left, mut best);
        if l.bst and l.hi < val { size += l.size; lo = l.lo; } else { bst = false; }
    }
    if nodes[node].right != -1 {
        let r = info(nodes, nodes[node].right, mut best);
        if r.bst and r.lo > val { size += r.size; hi = r.hi; } else { bst = false; }
    }
    if bst and size > best {
        *best = size;
    }
    return Info { bst: bst, size: size, lo: lo, hi: hi };
}

fn triple(n: i64) -> (i64, i64, i64) {
    return (n, n + 1, n + 2);
}

fn five(n: i64) -> (i64, i64, i64, i64, i64) {
    return (n, n + 1, n + 2, n + 3, n + 4);
}

fn info_sum(i: Info) -> i64 {
    return i.size + i.lo + i.hi;
}

fn owned(n: i64) -> (String, i64) {
    return (n.to_string(), n);
}

fn label(nodes: ref Vec[Node], node: i64, depth: i64) -> String {
    if node == -1 {
        return "-";
    }
    let l = label(nodes, nodes[node].left, depth + 1);
    let r = label(nodes, nodes[node].right, depth + 1);
    return "(" + l + " " + nodes[node].val.to_string() + "@" + depth.to_string() + " " + r + ")";
}

fn swap_pair(p: (i64, bool)) -> (bool, i64) {
    return (p.1, p.0 * 2);
}

fn main() {
    let mut nodes: Vec[Node] = Vec.new();
    nodes.push(Node { val: 5, left: 1, right: 2 });
    nodes.push(Node { val: 3, left: 3, right: -1 });
    nodes.push(Node { val: 8, left: -1, right: 4 });
    nodes.push(Node { val: 1, left: -1, right: -1 });
    nodes.push(Node { val: 9, left: -1, right: -1 });
    let (r, s) = pair(nodes, 0);
    println(r.max(s));
    let sp = span(nodes, 0);
    println(sp.lo);
    println(sp.ok);
    let mut best = 0;
    let i = info(nodes, 0, mut best);
    println(i.size);
    println(best);
    println(i.bst);
    println(i.lo);
    println(i.hi);
    println(info_sum(i));
    let (a, b, c) = triple(4);
    println(f"{a} {b} {c}");
    let fs: Vec[Fn(i64) -> (i64, i64, i64)] = vec![triple];
    let (a, b, c) = fs[0](7);
    println(f"{a} {b} {c}");
    let (a, b, c, d, e) = five(10);
    println(f"{a} {b} {c} {d} {e}");
    let (text, n) = owned(19);
    println(f"{text} {n}");
    println(label(nodes, 0, 0));
    let (b, d) = swap_pair((21, true));
    println(b);
    println(d);
}
"#;

const WANT: &str = "15\n1\ntrue\n5\n5\ntrue\n1\n9\n15\n4 5 6\n7 8 9\n10 11 12 13 14\n19 19\n(((- 1@2 -) 3@1 -) 5@0 (- 8@1 (- 9@2 -)))\ntrue\n42\n";

#[test]
fn mir_pair_results_and_sret_results_keep_parameters_in_registers() {
    let interp = karac::mir::lower::run_source(SRC).expect("MIR interpreter");
    assert_eq!(interp.output, WANT);
    let lowered = karac::mir::lower::build_source(SRC).expect("MIR");
    karac::mir::lower::compiled_check(&lowered).expect("checks");
    let ir = karac::backend::mir::compile_mir_ir(&lowered.program, &lowered.tys).expect("IR");
    for want in [
        "define internal { i64, i64 } @kara.pair(ptr",
        "define internal { i64, i8 } @kara.span(ptr",
        "define internal i64 @kara.info_sum(ptr",
        "define internal void @kara.five(ptr",
        "define internal void @kara.owned(ptr",
        "define internal void @kara.label(ptr",
        "define internal { i8, i64 } @kara.swap_pair({ i64, i8 }",
        // The runtime keeps no pointer it is passed to grow a vector, so
        // a local vector's slot is out of reach of stores through its
        // buffer (kata 343's `best[i] = whole`).
        "declare void @karac_mir_vec_reserve(ptr captures(none), i64, i64)",
    ] {
        assert!(ir.contains(want), "no `{want}` in:\n{ir}");
    }
    let wide = cfg!(target_arch = "aarch64")
        && (cfg!(target_os = "macos") || cfg!(target_os = "linux"))
        && std::env::var("KARAC_MIR_WIDE_RET_REGS").as_deref() != Ok("0");
    check_info_abi(&ir, wide);
    let dir = std::env::temp_dir().join(format!("karac-mir-pair-sret-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("main.kara");
    std::fs::write(&src, SRC).unwrap();
    let jit = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("__mir-llvm-run")
        .arg(&src)
        .output()
        .expect("LLVM JIT");
    assert!(
        jit.status.success(),
        "{}",
        String::from_utf8_lossy(&jit.stderr)
    );
    assert_eq!(String::from_utf8(jit.stdout).unwrap(), WANT);
    let (obj, exe) = (dir.join("main.o"), dir.join("main"));
    karac::backend::mir_aot::compile_object(&ir, &obj, 2).expect("object");
    let linked = common::link_or_skip(karac::backend::driver::link_executable(
        &obj.to_string_lossy(),
        &exe.to_string_lossy(),
    ));
    if linked.is_some() {
        let out = Command::new(&exe).output().expect("run");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap(), WANT);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The register-only result must not change the argument convention, and
/// records containing String or larger than four fields still use memory.
fn check_info_abi(ir: &str, wide: bool) {
    if wide {
        assert!(
            ir.contains("define internal { i8, i64, i64, i64 } @kara.info(ptr noalias readonly align 8 dereferenceable(24) %0, i64 %1, ptr align 8 dereferenceable(8) %2)"),
            "info must return in registers: {ir}"
        );
        assert!(ir.contains("define internal { i64, i64, i64 } @kara.triple(i64"));
    } else {
        let refs = "ptr noalias readonly align 8 dereferenceable(24) %1, i64 %2, \
                    ptr align 8 dereferenceable(8) %3)";
        assert!(
            ir.contains(&format!("@kara.info(ptr noalias %0, {refs}"))
                || ir.contains(&format!("@kara.info(ptr %0, {refs}")),
            "info's parameters are not in registers: {ir}"
        );
        assert!(ir.contains("define internal void @kara.triple(ptr"));
    }
    // The function-value adapter and taking Info as a parameter retain the
    // pointer convention, even when the direct return is a register record.
    assert!(ir.contains("define internal void @kara.triple.ptr(ptr"));
    for want in [
        "define internal i64 @kara.info_sum(ptr",
        "define internal void @kara.five(ptr",
        "define internal void @kara.owned(ptr",
    ] {
        assert!(ir.contains(want), "missing {want}");
    }
}

#[test]
fn cross_target_wide_return_abi_is_narrow_and_reversible() {
    let dir = std::env::temp_dir().join(format!("karac-wide-ret-cross-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("main.kara");
    std::fs::write(&src, SRC).unwrap();
    for (index, (target, enabled, wide)) in [
        ("aarch64-apple-darwin", "1", true),
        ("aarch64-unknown-linux-gnu", "1", true),
        ("x86_64-unknown-linux-gnu", "1", false),
        ("aarch64-linux-android", "1", false),
        ("aarch64-apple-darwin", "0", false),
    ]
    .into_iter()
    .enumerate()
    {
        let ir_path = dir.join(format!("main-{index}.ll"));
        // Deliberately stop at the linker: this host need not have the
        // target runtime archive, nor execute code for another architecture.
        let out = Command::new(env!("CARGO_BIN_EXE_karac"))
            .current_dir(&dir)
            .args(["build", "--release", "--target", target, "main.kara"])
            .env("KARAC_MIR_WIDE_RET_REGS", enabled)
            .env("KARAC_AUTO_PAR", "0")
            .env("KARAC_MIR_LL", &ir_path)
            .env("KARAC_RUNTIME", dir.join("missing-runtime.a"))
            .output()
            .expect("cross compile");
        assert!(!out.status.success(), "{target}: expected a link refusal");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("error[link]"), "{target}: {stderr}");
        let ir = std::fs::read_to_string(&ir_path).expect("cross-target IR");
        check_info_abi(&ir, wide);
    }
    let _ = std::fs::remove_dir_all(dir);
}
