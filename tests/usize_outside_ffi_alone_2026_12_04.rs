//! B-2026-12-04-48, the W0327 kata sweep: `usize_outside_ffi`'s fix for a
//! cast a `let` binds retyped that binding alone. In a function where the
//! binding still met a `usize` the lint left to its context (`len[x - l
//! as usize]` after `let x = x as usize;`, kata 1562) the fixed program was
//! refused, and where it fed a `usize` floor (`c.saturating_sub(k)`, kata
//! 2370) it went below 0 and the run stopped on an index. Such a function's
//! casts outside an index are not linted; one in another function still
//! is. Since B-2026-12-04-6 every cast is linted, so kata 1562's two
//! change together.

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn file(src: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-usize-alone-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, src).unwrap();
    f
}

fn karac(args: &[&str], f: &std::path::Path) -> (bool, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(f)
        .output()
        .unwrap();
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).to_string(),
        String::from_utf8_lossy(&o.stderr).to_string(),
    )
}

/// The W0327 count `karac check` reports, and that the program checks
/// clean and prints `out` before and after `karac fix`.
fn lint_count_and_fix_keeps(src: &str, out: &str) -> usize {
    let f = file(src);
    let (_, json, _) = karac(&["check", "--output=json"], &f);
    let n = json.matches("\"lint_name\":\"usize_outside_ffi\"").count();
    let (ok, o, e) = karac(&["__mir-run"], &f);
    assert!(ok && o == out, "before the fix: {o}{e}");
    karac(&["fix"], &f);
    let text = std::fs::read_to_string(&f).unwrap();
    let (clean, o, e) = karac(&["check"], &f);
    assert!(clean, "refused after the fix:\n{text}\n{o}{e}");
    let (ok, o, e) = karac(&["__mir-run"], &f);
    assert!(ok && o == out, "after the fix:\n{text}\n{o}{e}");
    n
}

#[test]
fn a_let_bound_cast_and_the_cast_it_meets_change_together_b_2026_12_04_48() {
    let n = lint_count_and_fix_keeps(
        "fn spread(arr: Vec[i32]) -> Vec[i32] {
    let mut len = Vec.filled(arr.len() + 2, 0i32);
    for x in arr.iter() {
        let x = x as usize;
        let l = len[x - 1];
        len[x + l as usize] = l + 1;
    }
    len
}
fn main() {
    println(f\"{spread([1, 2, 3].to_vec())}\");
}
",
        "[0, 1, 0, 1, 0]\n",
    );
    assert_eq!(n, 2);
}

#[test]
fn a_let_bound_cast_feeding_a_usize_floor_stays_b_2026_12_04_48() {
    let n = lint_count_and_fix_keeps(
        "fn low(c: i32, k: i32) -> i32 {
    let k = k as usize;
    let c = c as usize;
    let lo = c.saturating_sub(k);
    lo as i32
}
fn main() {
    println(f\"{low(1, 3)} {low(5, 3)}\");
}
",
        "0 2\n",
    );
    assert_eq!(n, 0);
}

#[test]
fn a_let_bound_cast_in_another_function_is_still_linted() {
    let n = lint_count_and_fix_keeps(
        "fn low(c: i32, k: i32) -> i32 {
    let k = k as usize;
    let c = c as usize;
    let lo = c.saturating_sub(k);
    lo as i32
}
fn twice(a: i32) -> i64 {
    let b = a as usize;
    b as i64 * 2
}
fn main() {
    println(f\"{low(1, 3)} {twice(4)}\");
}
",
        "0 8\n",
    );
    assert_eq!(n, 1);
}

#[test]
fn a_let_bound_cast_beside_a_usize_suffix_stays_b_2026_12_04_48() {
    let n = lint_count_and_fix_keeps(
        "fn most(s: String, cap: i32) -> i64 {
    let mut cnt = [0usize; 3];
    for b in s.bytes() {
        cnt[(b - b'a') as usize] += 1;
    }
    let limit = cap as usize;
    cnt[0].min(limit) as i64
}
fn main() {
    println(f\"{most(\"aab\".to_string(), 1)} {most(\"aab\".to_string(), 5)}\");
}
",
        "1 2\n",
    );
    assert_eq!(n, 1);
}
