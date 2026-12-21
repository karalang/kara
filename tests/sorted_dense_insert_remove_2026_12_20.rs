//! B-2026-12-12-2: a sorted table still in its dense array shifts a
//! new entry in, and closes a removal's gap, in compiled code at the
//! place the search bisected to, instead of a runtime call that
//! searched again. Churn at dense sizes (`entry().or_insert` and
//! `remove`, the kata 1438 shape), growth past `dense_max` into the
//! tree and back down, `pop_first`/`pop_last`, a set, and a refill
//! after `clear` must each keep the table's order and length. The
//! expected output is a Python mirror's.
#![cfg(feature = "llvm")]

mod common;

use std::process::Command;

const SRC: &str = r#"fn main() {
    let mut seed: i64 = 1438;
    let mut check: i64 = 0;
    let mut counts: SortedMap[i32, i64] = SortedMap.new();
    let mut i: i64 = 0;
    while i < 200000 {
        seed = (seed * 1103515245 + 12345) % 2147483648;
        let k = (seed % 500 + 1) as i32;
        *counts.entry(k).or_insert(0) += 1;
        if counts[k] > 3 {
            counts.remove(k);
            check += 1;
        }
        i += 1;
    }
    check += counts.len() * 1000 + counts.first().unwrap().0 as i64;
    println(f"{check} {counts.len()}");
    let mut m: SortedMap[i64, i64] = SortedMap.new();
    let mut j: i64 = 0;
    while j < 3000 {
        seed = (seed * 1103515245 + 12345) % 2147483648;
        m.insert(seed % 5000, j);
        j += 1;
    }
    let mut s: i64 = 0;
    let mut q: i64 = 0;
    while q < 3000 {
        seed = (seed * 1103515245 + 12345) % 2147483648;
        s += m.remove(seed % 5000).unwrap_or(0) % 7;
        q += 2;
    }
    println(f"{m.len()} {s}");
    let f = m.pop_first().unwrap();
    let l = m.pop_last().unwrap();
    let mut total: i64 = 0;
    for (k, v) in m.iter() { total += k * 3 + v; }
    println(f"{f.0} {f.1} {l.0} {l.1} {m.len()} {total}");
    let mut set: SortedSet[i32] = SortedSet.new();
    for x in [5, 1, 9, 5, 3] { set.insert(x); }
    println(f"{set.remove(5)} {set.pop_first().unwrap()} {set.pop_last().unwrap()} {set.len()}");
    let mut e: SortedMap[i64, i64] = SortedMap.new();
    e[7] = 10;
    *e.entry(7).or_insert(99) += 2;
    println(f"{e[7]} {e.len()}");
    e.clear();
    e.insert(2, 20);
    *e.entry(1).or_insert(5) += 1;
    println(f"{e.len()} {e.first().unwrap().0} {e[1]} {e[2]}");
}
"#;

const WANT: &str =
    "418821 369\n1689 1795\n1 2838 4999 256 1687 15377747\ntrue 1 9 1\n12 1\n2 1 6 20\n";

fn compiled(src: &str) -> Option<String> {
    let lowered = karac::mir::lower::build_source(src).expect("MIR");
    karac::mir::lower::compiled_check(&lowered).expect("checks");
    let ir = karac::backend::mir::compile_mir_ir(&lowered.program, &lowered.tys).expect("IR");
    let dir = std::env::temp_dir().join(format!(
        "karac-sorted-dense-insert-remove-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let (obj, exe) = (dir.join("main.o"), dir.join("main"));
    karac::backend::mir_aot::compile_object(&ir, &obj, 2).expect("object");
    common::link_or_skip(karac::backend::driver::link_executable(
        &obj.to_string_lossy(),
        &exe.to_string_lossy(),
    ))?;
    let out = Command::new(&exe).output().expect("run");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(String::from_utf8(out.stdout).unwrap())
}

#[test]
fn sorted_dense_insert_remove_keeps_order() {
    let interp = karac::mir::lower::run_source(SRC).expect("MIR interpreter");
    assert_eq!(interp.output, WANT);
    if let Some(out) = compiled(SRC) {
        assert_eq!(out, WANT);
    }
}
