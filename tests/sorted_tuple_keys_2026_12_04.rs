//! A sorted table keyed by a tuple of two or three `i64`s
//! (B-2026-12-02-214) compares keys in place: the backend hands the runtime
//! `karac_mir_cmp_i64x2` / `karac_mir_cmp_i64x3` as the key's order, and the
//! B-tree recognises them, caches the first two words of each child's first
//! key next to the child, and searches nodes on those words without a call.
//! The pins: every pair of six first words and seven second words (both
//! extremes, mixed signs, equal first words) inserted in rising and in
//! falling order, `range`, `floor`, `ceiling`, `lower`, `higher`,
//! `contains` and `remove` on them, a three-word map whose keys share
//! their first two words; and 60000 random inserts, removals and floor or
//! ceiling queries on small mixed-sign words, run on both the specialised
//! keys and on keys with a trailing `i32` that the generic glue compares,
//! checked against each other operation by operation and element by
//! element. On the interpreter, the built binary (whose IR must name both
//! comparators) and ASan.

#![cfg(feature = "llvm")]

mod common;

use std::process::Command;

const SRC: &str = r#"fn main() {
    let z = (env.args().len() as i64) - 1;
    let lo: i64 = -9223372036854775807 - 1 + z;
    let hi: i64 = 9223372036854775807 - z;
    let firsts: Vec[i64] = [lo, -2, -1, 0, 1, hi];
    let seconds: Vec[i64] = [lo, -5, -1, 0, 1, 5, hi];
    let mut up: SortedSet[(i64, i64)] = SortedSet.new();
    let mut down: SortedSet[(i64, i64)] = SortedSet.new();
    let mut map3: SortedMap[(i64, i64, i64), i64] = SortedMap.new();
    let mut n = 0;
    for a in firsts.iter() {
        for b in seconds.iter() {
            up.insert((a, b));
            map3.insert((b, a, b), n);
            map3.insert((b, a, 0 - n), n);
            n += 1;
        }
    }
    let mut i = firsts.len() - 1;
    while i >= 0 {
        let mut j = seconds.len() - 1;
        while j >= 0 {
            down.insert((firsts[i], seconds[j]));
            j -= 1;
        }
        i -= 1;
    }
    println(f"{up.len()} {down.len()} {up == down}");
    let mut line = "".to_string();
    for (a, b) in up.range((-1 + z, lo), (1 + z, lo)) { line.push_str(f"({a},{b})"); }
    println(line);
    let probes: Vec[(i64, i64)] = [(0, 3), (-1, hi), (1, lo), (-2, -1), (0, 0), (lo, lo), (hi, hi)];
    for p in probes.iter() {
        println(f"{p} floor {up.floor(p)} ceiling {up.ceiling(p)} lower {down.lower(p)} higher {down.higher(p)} {up.contains(p)}");
    }
    line = "".to_string();
    for (k, v) in map3.range_inclusive((-1 + z, lo, lo), (0 + z, hi, hi)) { line.push_str(f"{k}={v} "); }
    println(line);
    println(f"{map3.first()} {map3.last()} {map3.get((0, -1, 0 - 17))} {map3.get((0, -1, 0))} {map3.get((0, -1, 17))}");
    for p in probes.iter() { up.remove(p); down.remove(p); }
    println(f"{up.len()} {up.min()} {up.max()} {up == down}");

    // The same random operations on the specialised keys and on keys the
    // generic glue compares, which order the same way.
    let mut s: i64 = 88172645463325252 + z;
    let mut fast2: SortedSet[(i64, i64)] = SortedSet.new();
    let mut slow2: SortedSet[(i64, i64, i32)] = SortedSet.new();
    let mut fast3: SortedMap[(i64, i64, i64), i64] = SortedMap.new();
    let mut slow3: SortedMap[(i64, i64, i64, i32), i64] = SortedMap.new();
    let mut bad = 0;
    for r in 0..60000 {
        s = s ^ (s << 13);
        s = s ^ (s >> 7);
        s = s ^ (s << 17);
        let a = s % 4;
        let b = (s >> 8) % 6000;
        let c = (s >> 24) % 3;
        let op = (s >> 40) % 8;
        if op < 5 {
            if fast2.insert((a, b)) != slow2.insert((a, b, 0)) { bad += 1; }
            if fast3.insert((c, a, b), r) != slow3.insert((c, a, b, 0), r) { bad += 1; }
        } else if op < 7 {
            if fast2.remove((a, b)) != slow2.remove((a, b, 0)) { bad += 1; }
            if fast3.remove((c, a, b)) != slow3.remove((c, a, b, 0)) { bad += 1; }
        } else {
            let f = match fast2.floor((a, b)) { Some((x, y)) => x * 100000 + y, None => 0 };
            let g = match slow2.floor((a, b, 0)) { Some((x, y, _)) => x * 100000 + y, None => 0 };
            if f != g { bad += 1; }
            let f3 = match fast3.ceiling((c, a, b)) { Some(((x, y, w), v)) => x * 7 + y * 100000 + w + v, None => 0 };
            let g3 = match slow3.ceiling((c, a, b, 0)) { Some(((x, y, w, _), v)) => x * 7 + y * 100000 + w + v, None => 0 };
            if f3 != g3 { bad += 1; }
        }
    }
    let mut h: i64 = 0;
    let mut it = slow2.iter();
    for (a, b) in fast2.iter() {
        h = (h * 31 + a * 7 + b) % 1000000007;
        match it.next() {
            Some((x, y, _)) => { if x != a or y != b { bad += 1; } },
            None => { bad += 1; },
        }
    }
    let mut it3 = slow3.iter();
    for ((a, b, c), v) in fast3.iter() {
        h = (h * 31 + a * 5 + b * 3 + c + v) % 1000000007;
        match it3.next() {
            Some(((x, y, w, _), u)) => { if x != a or y != b or w != c or u != v { bad += 1; } },
            None => { bad += 1; },
        }
    }
    println(f"{fast2.len()} {fast3.len()} {h} {bad} wrong");
}
"#;

const WANT: &str = "42 42 true\n(-1,-9223372036854775808)(-1,-5)(-1,-1)(-1,0)(-1,1)(-1,5)(-1,9223372036854775807)(0,-9223372036854775808)(0,-5)(0,-1)(0,0)(0,1)(0,5)(0,9223372036854775807)\n(0, 3) floor Some((0, 1)) ceiling Some((0, 5)) lower Some((0, 1)) higher Some((0, 5)) false\n(-1, 9223372036854775807) floor Some((-1, 9223372036854775807)) ceiling Some((-1, 9223372036854775807)) lower Some((-1, 5)) higher Some((0, -9223372036854775808)) true\n(1, -9223372036854775808) floor Some((1, -9223372036854775808)) ceiling Some((1, -9223372036854775808)) lower Some((0, 9223372036854775807)) higher Some((1, -5)) true\n(-2, -1) floor Some((-2, -1)) ceiling Some((-2, -1)) lower Some((-2, -5)) higher Some((-2, 0)) true\n(0, 0) floor Some((0, 0)) ceiling Some((0, 0)) lower Some((0, -1)) higher Some((0, 1)) true\n(-9223372036854775808, -9223372036854775808) floor Some((-9223372036854775808, -9223372036854775808)) ceiling Some((-9223372036854775808, -9223372036854775808)) lower None higher Some((-9223372036854775808, -5)) true\n(9223372036854775807, 9223372036854775807) floor Some((9223372036854775807, 9223372036854775807)) ceiling Some((9223372036854775807, 9223372036854775807)) lower Some((9223372036854775807, 5)) higher None true\n(-1, -9223372036854775808, -2)=2 (-1, -9223372036854775808, -1)=2 (-1, -2, -9)=9 (-1, -2, -1)=9 (-1, -1, -16)=16 (-1, -1, -1)=16 (-1, 0, -23)=23 (-1, 0, -1)=23 (-1, 1, -30)=30 (-1, 1, -1)=30 (-1, 9223372036854775807, -37)=37 (-1, 9223372036854775807, -1)=37 (0, -9223372036854775808, -3)=3 (0, -9223372036854775808, 0)=3 (0, -2, -10)=10 (0, -2, 0)=10 (0, -1, -17)=17 (0, -1, 0)=17 (0, 0, -24)=24 (0, 0, 0)=24 (0, 1, -31)=31 (0, 1, 0)=31 (0, 9223372036854775807, -38)=38 (0, 9223372036854775807, 0)=38 \nSome(((-9223372036854775808, -9223372036854775808, -9223372036854775808), 0)) Some(((9223372036854775807, 9223372036854775807, 9223372036854775807), 41)) Some(17) Some(17) None\n36 Some((-9223372036854775808, -5)) Some((9223372036854775807, 5)) true\n28531 40192 -760992596 0 wrong\n";

fn karac() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_karac"));
    c.env("KARAC_AUTO_PAR", "0");
    c
}

#[test]
fn sorted_tuple_keys_compare_in_place_like_the_generic_glue() {
    let d = std::env::temp_dir().join(format!("karac-sorted-tuple-keys-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let file = d.join("main.kara");
    std::fs::write(&file, SRC).unwrap();
    let file = file.to_str().unwrap();
    let interp = karac().args(["__mir-run", file]).output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&interp.stdout),
        WANT,
        "{}",
        String::from_utf8_lossy(&interp.stderr)
    );
    let exe = d.join("main");
    let ll = d.join("main.ll");
    let built = karac()
        .env("KARAC_MIR_LL", &ll)
        .args(["build", file, "-o", exe.to_str().unwrap()])
        .output()
        .unwrap();
    let why = String::from_utf8_lossy(&built.stderr).to_string();
    if common::link_or_skip(if built.status.success() {
        Ok(())
    } else {
        Err(why)
    })
    .is_none()
    {
        return;
    }
    let ran = Command::new(&exe).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&ran.stdout), WANT);
    let ir = std::fs::read_to_string(&ll).unwrap();
    for name in ["@karac_mir_cmp_i64x2", "@karac_mir_cmp_i64x3"] {
        assert!(ir.contains(name), "the IR never names {name}");
    }
    if std::env::var_os("KARAC_SKIP_ASAN_TESTS").is_none() {
        let asan = karac().args(["__mir-llvm-asan", file]).output().unwrap();
        let err = String::from_utf8_lossy(&asan.stderr);
        // A stale archive or KARAC_REQUIRE_RUNTIME_ARCHIVE=1 fails here (B-2026-11-21-10).
        if !(asan.status.code() == Some(3)
            && err.contains("Linker failed")
            && common::link_or_skip(Err(err.to_string())).is_none())
        {
            assert!(asan.status.success(), "{err}");
            assert_eq!(String::from_utf8_lossy(&asan.stdout), WANT);
        }
    }
    let _ = std::fs::remove_dir_all(&d);
}
