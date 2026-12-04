//! A `usize` cast beside an `i64` in a bitwise operation, Rust's index
//! habit: `let nx = x ^ grid[i + 1][j] as usize;` with `x` an `i64` loop
//! variable already used as an index. The arithmetic operators had a
//! machine fix for it since B-2026-10-25-10 (drop the cast over an `i64`,
//! retarget it to `i64` over a narrower integer); `^`, `&` and `|` drew
//! the same E0200 with none, so `karac fix` left a LeetCode solution
//! uncompilable. Kata 3393.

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

const SRC: &str = "fn spread(g: ref Vec[i32], h: ref Vec[i64]) -> i64 {
    let mut dp = Vec.filled(16, 0);
    for x in 0..16 {
        let cur = dp[x];
        let a = x ^ g[0] as usize;
        let (low, high) = (h[0], h[1]);
        let b = x & low as usize;
        let c = high as usize | x;
        dp[a] = cur + 1;
        dp[b] += 2;
        dp[c] += 3;
    }
    dp.iter().enumerate().map(|(i, v)| i * v).sum()
}

fn main() {
    println(f\"{spread([3].to_vec(), [5, 8].to_vec())}\");
}
";

#[test]
fn a_usize_cast_beside_an_i64_in_a_bitwise_operation_is_fixed() {
    let path = write("bitwise-usize-cast", SRC);
    let before = karac(&["check", &path]);
    let err = String::from_utf8_lossy(&before.stderr).to_string()
        + &String::from_utf8_lossy(&before.stdout);
    assert!(!before.status.success(), "{err}");
    assert!(
        err.contains("in a bitwise operation — sizes, lengths and indices are `i64` in Kāra"),
        "{err}"
    );
    assert!(err.contains("cast to `i64`"), "{err}");
    assert!(err.contains("drop the `as usize`"), "{err}");
    let fixed = karac(&["fix", &path]);
    assert!(
        fixed.status.success(),
        "{}",
        String::from_utf8_lossy(&fixed.stderr)
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("let a = x ^ g[0];"), "{text}");
    assert!(text.contains("let b = x & low;"), "{text}");
    assert!(text.contains("let c = high | x;"), "{text}");
    let after = karac(&["check", &path]);
    assert!(
        after.status.success(),
        "{}",
        String::from_utf8_lossy(&after.stderr)
    );
    let run = karac(&["__mir-run", &path]);
    assert_eq!(String::from_utf8_lossy(&run.stdout), "650\n");
    let _ = std::fs::remove_file(&path);
}
