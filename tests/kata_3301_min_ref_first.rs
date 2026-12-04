//! B-2026-12-04-44: the free `min` / `max` take `own T`, and pass 1 of
//! generic argument inference solved `T` from the first argument as
//! written. Given a borrowed `Copy` value first, `T` became `ref i64`:
//! `min(x, 4)` over a `Vec[i64]`'s `.iter()` was refused E0200 ("expected
//! 'ref i64', found 'i64'"), and `min(limit, ceiling - 1)` over a
//! `SortedMap`'s `.iter().rev()` checked clean and then stopped every
//! backend with "invalid MIR: assigning i64 to _N of type ref i64". The
//! swapped order worked. A borrowed `Copy` value now solves a bare type
//! parameter as the value, as `Vec.filled(2, k)` takes its element, so
//! both orders check and run. Kata 3301.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

fn write(name: &str, src: &str) -> String {
    let path = std::env::temp_dir().join(format!("karac-{name}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    path.to_str().unwrap().to_string()
}

const SRC: &str = "fn vec_orders(v: ref Vec[i64]) -> String {
    let mut out = \"\";
    for x in v.iter() {
        out = out + f\"{min(x, 4)}{min(4, x)}{max(x, 4)}{max(4, x)}{x.min(4)}{x.max(4)} \";
    }
    out
}

fn tower_sum(counts: ref SortedMap[i64, i64], start: i64) -> i64 {
    let mut ceiling = start;
    let mut total = 0;
    for (limit, c) in counts.iter().rev() {
        let top = min(limit, ceiling - 1);
        let bottom = top - c + 1;
        total += (top + bottom) * c / 2;
        ceiling = bottom;
    }
    total
}

fn tower_sum_swapped(counts: ref SortedMap[i64, i64], start: i64) -> i64 {
    let mut ceiling = start;
    let mut total = 0;
    for (limit, c) in counts.iter().rev() {
        let top = min(ceiling - 1, limit);
        let bottom = top - c + 1;
        total += (top + bottom) * c / 2;
        ceiling = bottom;
    }
    total
}

fn map_forms(counts: ref SortedMap[i64, i64]) -> String {
    let mut out = \"\";
    let floor = 3;
    for (limit, c) in counts.iter().rev() {
        out = out + f\"{max(limit, floor + 1)}{max(floor + 1, limit)}{limit.min(floor + 1)}{c.max(floor - 1)} \";
    }
    out
}

fn main() {
    let v: Vec[i64] = [3, 5].to_vec();
    println(vec_orders(v));
    let mut counts: SortedMap[i64, i64] = SortedMap.new();
    counts.insert(10, 2);
    counts.insert(4, 1);
    counts.insert(2, 1);
    println(f\"{tower_sum(counts, 100)} {tower_sum_swapped(counts, 100)}\");
    println(map_forms(counts));
}
";

const WANT: &str = "334434 445545 \n25 25\n101042 4442 4422 \n";

#[test]
fn kata_3301_min_ref_first_checks() {
    let p = write("k3301-min-check", SRC);
    let out = karac(&["check", &p]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn kata_3301_min_ref_first_interp() {
    let p = write("k3301-min-interp", SRC);
    let out = karac(&["__mir-run", &p]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), WANT);
}

#[cfg(feature = "llvm")]
#[test]
fn kata_3301_min_ref_first_llvm() {
    let p = write("k3301-min-llvm", SRC);
    let out = karac(&["__mir-llvm-run", &p]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), WANT);
}
