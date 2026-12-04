//! `isqrt` on integers up to 64 bits (B-2026-12-02-217). The compiled
//! root is the `f64` root, tested with two independent squares and
//! corrected out of line only when it misses. These pins check that the
//! answer is still the floor of the square root wherever the `f64` root
//! can be off: next to every square from 2^1 to 2^32, above 2^52 where
//! the conversion to `f64` first rounds, at `i64::MAX` and `u64::MAX`, and
//! on 200000 pseudo-random values of every magnitude. Every value is made
//! at run time, so LLVM folds none of the roots away. Each run checks
//! itself against `r*r <= x < (r+1)*(r+1)` in `u128`, and the printed
//! values are Python's `math.isqrt`.

use std::process::Command;

const SRC: &str = r#"fn ok(x: u64) -> bool {
    let r = x.isqrt() as u128;
    let v = x as u128;
    r * r <= v and (r + 1) * (r + 1) > v
}

fn main() {
    let z = (env.args().len() as u64) - 1;
    let mut bad = 0;
    let mut n = 0;
    let mut k: u128 = 2;
    while k <= 4294967296 {
        for j in k - 2..k + 3 {
            for d in 0..3 {
                let x = j * j + d;
                if x >= 1 and x - 1 <= 18446744073709551615 {
                    n += 1;
                    if not ok((x - 1) as u64 + z) { bad += 1; }
                }
            }
        }
        k = k * 2;
    }
    let mut s: u64 = 88172645463325252 + z;
    for i in 0..200000 {
        s = s ^ (s << 13);
        s = s ^ (s >> 7);
        s = s ^ (s << 17);
        let x = s >> (i % 64) as u64;
        n += 1;
        if not ok(x) { bad += 1; }
    }
    println(f"{n} checked, {bad} wrong");
    let us: Vec[u64] = [0, 1, 2, 3, 4, 4503599627370497, 9007199254740991, 9007199254740993,
        4503599761588224, 4611686018427387904, 18446744065119617025, 18446744065119617024,
        18446744073709551615];
    let mut line = "".to_string();
    for u in us.iter() { line.push_str(f"{(u + z).isqrt()} "); }
    println(line);
    let is: Vec[i64] = [9223372036854775807, 9223372030926249001, 9223372030926249000, 4611686014132420609];
    line = "".to_string();
    for i in is.iter() { line.push_str(f"{(i + z as i64).isqrt()} "); }
    println(line);
    let a: i32 = 2147395600 + z as i32;
    let b: i32 = 2147395599 + z as i32;
    let c: u32 = 4294967295 + z as u32;
    let d: u8 = 255 + z as u8;
    let e: u16 = 65535 + z as u16;
    println(f"{a.isqrt()} {b.isqrt()} {c.isqrt()} {d.isqrt()} {e.isqrt()}");
}
"#;

const WANT: &str = "200471 checked, 0 wrong\n0 1 1 1 2 67108864 94906265 94906265 67108864 2147483648 4294967295 4294967294 4294967295 \n3037000499 3037000499 3037000498 2147483647 \n46340 46339 65535 15 255\n";

fn run(cmd: &str) -> (bool, String, String) {
    let d = std::env::temp_dir().join(format!("karac-isqrt-{cmd}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let file = d.join("main.kara");
    std::fs::write(&file, SRC).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .env("KARAC_AUTO_PAR", "0")
        .arg(cmd)
        .arg(&file)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&d);
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn isqrt_is_the_floor_wherever_the_f64_root_can_miss_interpreted() {
    let (ok, out, err) = run("__mir-run");
    assert!(ok, "{err}");
    assert_eq!(out, WANT);
}

#[cfg(feature = "llvm")]
#[test]
fn isqrt_is_the_floor_wherever_the_f64_root_can_miss_compiled() {
    let (ok, out, err) = run("__mir-llvm-run");
    assert!(ok, "{err}");
    assert_eq!(out, WANT);
}
