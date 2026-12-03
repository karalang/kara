//! B-2026-12-03-75, kata 3071: `cnt[*v as usize] += 1` and `let a =
//! e[0] as usize;` passed `karac check` silently, and `karac fix` left
//! them, though design.md §5 keeps `usize` for FFI and indices are `i64`.
//! The `usize_outside_ffi` lint (W0327, review ruling 2026-12-03) warns on
//! each such cast in a program with no FFI surface, and the fix writes
//! `as i64` or drops a cast the index does not need. A cast in a program
//! with an `extern` item, which may feed an `extern` parameter, stays
//! silent.

mod common;

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn file(src: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-usize-outside-ffi-{}-{}",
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

/// `karac fix` until nothing changes; the fixed text checks clean and
/// prints `out` on the interpreter and, with the backend, compiled.
fn mend(src: &str, out: &str) -> String {
    let f = file(src);
    let mut text = src.to_string();
    for _ in 0..6 {
        karac(&["fix"], &f);
        let now = std::fs::read_to_string(&f).unwrap();
        if now == text {
            break;
        }
        text = now;
    }
    let (clean, o, e) = karac(&["check"], &f);
    assert!(clean, "still refused after the fix:\n{text}\n{o}{e}");
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    };
    for cmd in backends {
        let (ok, o, e) = karac(&[cmd], &f);
        if *cmd != "__mir-run"
            && common::link_or_skip(if ok { Ok(()) } else { Err(e.clone()) }).is_none()
        {
            continue;
        }
        assert!(ok, "{cmd}: {e}");
        assert_eq!(o, out, "{cmd}\n{text}");
    }
    text
}

fn lint_count(src: &str) -> (usize, String) {
    let f = file(src);
    let (_, o, e) = karac(&["check", "--output=json"], &f);
    (
        o.matches("\"lint_name\":\"usize_outside_ffi\"").count(),
        o + &e,
    )
}

#[test]
fn an_index_cast_and_a_let_bound_cast_take_i64_b_2026_12_03_75() {
    let src = "fn main() {
    let v: Vec[i64] = [1, 2, 2, 0];
    let mut cnt: Vec[i64] = Vec.filled(3, 0);
    for x in v.iter() {
        cnt[*x as usize] += 1;
    }
    let small: i32 = 1;
    let a = small as usize;
    let (b, c) = (v[1] as isize, v[2]);
    println(f\"{cnt} {cnt[a]} {b} {c}\");
}
";
    let (n, out) = lint_count(src);
    assert_eq!(n, 3, "{out}");
    assert!(out.contains("W0327"), "{out}");
    let text = mend(src, "[1, 1, 2] 1 2 2\n");
    assert!(text.contains("cnt[*x] += 1;"), "{text}");
    assert!(text.contains("let a = small as i64;"), "{text}");
    assert!(!text.contains("usize") && !text.contains("isize"), "{text}");
}

#[test]
fn a_cast_in_a_program_with_an_extern_item_stays_silent() {
    let (n, out) = lint_count(
        "/// # Safety
/// `malloc` and `free` are libc's.
unsafe extern \"C\" {
    fn malloc(size: usize) -> *mut u8;
    fn free(p: *mut u8);
}
fn main() {
    let k: i64 = 16;
    let n = k as usize;
    let p = unsafe { malloc(n) };
    unsafe { free(p) };
    println(f\"{n}\");
}
",
    );
    assert_eq!(n, 0, "{out}");
}

/// B-2026-12-02-215's two pieces: an index cast in an f-string hole is
/// linted and fixed as one outside it, and each cast keeps the `#[allow]`
/// scope it was checked in, so `pick`'s cast stays while `main`'s goes.
#[test]
fn a_hole_index_cast_is_fixed_and_an_allowed_function_keeps_its_cast() {
    let src = "#[allow(usize_outside_ffi)]
fn pick(v: Vec[i32], i: i32) -> i32 {
    v[i as usize]
}
fn main() {
    let v: Vec[i32] = [1, 2, 0].to_vec();
    for j in v.iter() {
        println(f\"{v[*j as usize]}\");
    }
    println(f\"{pick(v, 1)}\");
}
";
    let (n, out) = lint_count(src);
    assert_eq!(n, 1, "{out}");
    let text = mend(src, "2\n0\n1\n2\n");
    assert!(text.contains("v[i as usize]"), "{text}");
    assert!(text.contains("{v[*j]}"), "{text}");
}

/// Kata 1920's Rust template, `nums.iter().map(|i| nums[i as usize])`,
/// takes the fix inside the closure (B-2026-12-02-215).
#[test]
fn kata_1920_build_array_index_cast_is_dropped() {
    let src = "fn build_array(nums: Vec[i32]) -> Vec[i32] {
    nums.iter().map(|i| nums[i as usize]).collect()
}
fn main() {
    let v: Vec[i32] = [0, 2, 1, 5, 3, 4].to_vec();
    println(f\"{build_array(v)}\");
}
";
    let (n, out) = lint_count(src);
    assert_eq!(n, 1, "{out}");
    let text = mend(src, "[0, 1, 2, 4, 5, 3]\n");
    assert!(text.contains("nums[i]"), "{text}");
}
