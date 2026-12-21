//! B-2026-12-12-1: a small hole-free hashed table of scalar keys is
//! scanned in compiled code (at most eight entries) instead of paying
//! a SipHash call and an index probe per lookup, which is what a
//! per-node `Map[char, i64]` trie paid per character. Growth past
//! eight, a removal leaving a hole (which sends searches back to the
//! probe), reinsertion, a set, and `entry().or_insert` on a scanned
//! miss (which hashes at the insert) must each keep the table's
//! contents. The expected output is a Python mirror's.
#![cfg(feature = "llvm")]

mod common;

use std::process::Command;

const SRC: &str = r#"fn main() {
    let mut m: Map[char, i64] = Map.new();
    let letters: Vec[char] = "abcdefgh".chars().collect();
    let mut i: i64 = 0;
    for c in letters.iter() {
        m.insert(c, i * 10);
        i += 1;
    }
    println(f"{m.len()} {m.get('c').unwrap_or(-1)} {m.get('z').unwrap_or(-1)}");
    println(f"{m.remove('c').unwrap_or(-1)} {m.len()} {m.get('c').unwrap_or(-1)}");
    m.insert('c', 99);
    println(f"{m.len()} {m['c']}");
    m.insert('i', 80);
    m.insert('j', 90);
    println(f"{m.len()} {m['a']} {m['j']} {m.get('z').unwrap_or(-1)}");
    println(f"{m.remove('a').unwrap_or(-1)} {m.remove('j').unwrap_or(-1)} {m.len()}");
    let mut s: Set[i64] = Set.new();
    for x in [5, 1, 9, 5, 3] { s.insert(x); }
    println(f"{s.contains(5)} {s.len()}");
    s.remove(5);
    s.insert(7);
    println(f"{s.contains(5)} {s.contains(7)} {s.len()}");
    let mut e: Map[i64, i64] = Map.new();
    e[7] = 10;
    *e.entry(7).or_insert(99) += 2;
    *e.entry(1).or_insert(5) += 1;
    println(f"{e[7]} {e[1]} {e.len()}");
}
"#;

const WANT: &str = "8 20 -1\n20 7 -1\n8 99\n10 0 90 -1\n0 90 8\ntrue 4\nfalse true 4\n12 6 2\n";

fn compiled(src: &str) -> Option<String> {
    let lowered = karac::mir::lower::build_source(src).expect("MIR");
    karac::mir::lower::compiled_check(&lowered).expect("checks");
    let ir = karac::backend::mir::compile_mir_ir(&lowered.program, &lowered.tys).expect("IR");
    let dir = std::env::temp_dir().join(format!("karac-small-map-scan-{}", std::process::id()));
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
fn small_map_scan_keeps_contents() {
    let interp = karac::mir::lower::run_source(SRC).expect("MIR interpreter");
    assert_eq!(interp.output, WANT);
    if let Some(out) = compiled(SRC) {
        assert_eq!(out, WANT);
    }
}
