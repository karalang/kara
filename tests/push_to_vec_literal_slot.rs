//! A list literal's `.to_vec()` pushed into a nested collection takes the
//! element slot's number type, as under an annotated `let` or at a
//! function's parameter: `v.push([1, 2].to_vec())` into a `Vec[Vec[i32]]`
//! builds a `Vec[i32]` (design.md §8 Literals; B-2026-11-26-6, kata 1406).
//! It was E0200 "expected 'Vec[i32]', found 'Vec[i64]'" with no fix.

mod common;

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static CALL: AtomicUsize = AtomicUsize::new(0);

fn file(src: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "karac-push-to-vec-literal-{}-{}",
        std::process::id(),
        CALL.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, src).unwrap();
    (dir, f)
}

/// `karac check` on `src`: whether it passed, and its output.
fn check(src: &str) -> (bool, String) {
    let (dir, f) = file(src);
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("check")
        .arg(&f)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// The program's stdout under `cmd`, after `karac check` accepted it;
/// `None` when a compiled backend cannot link.
fn run(src: &str, cmd: &str) -> Option<String> {
    let (ok, out) = check(src);
    assert!(ok, "check:\n{out}\n{src}");
    let (dir, f) = file(src);
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(cmd)
        .arg(&f)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    if cmd != "__mir-run" {
        common::link_or_skip(if out.status.success() {
            Ok(())
        } else {
            Err(err.clone())
        })?;
    }
    assert!(out.status.success(), "{cmd}: {err}\n{src}");
    Some(String::from_utf8(out.stdout).unwrap())
}

fn runs_everywhere(src: &str, want: &str) {
    let mut lanes = vec!["__mir-run"];
    if cfg!(feature = "llvm") {
        lanes.extend(["__mir-llvm-run", "__mir-llvm-asan"]);
    }
    for cmd in lanes {
        if let Some(out) = run(src, cmd) {
            assert_eq!(out, want, "{cmd}\n{src}");
        }
    }
}

#[test]
fn a_pushed_to_vec_literal_takes_the_slot_type() {
    runs_everywhere(
        "fn main() { let mut v: Vec[Vec[i32]] = Vec.new(); v.push([1, 2].to_vec()); \
         v.push([1, 2, 3, 7].to_vec()); let w: Vec[i32] = v[1].clone(); \
         println(f\"{v[0][1]} {w[3]} {v.len()}\"); \
         let mut u: Vec[Vec[u8]] = Vec.new(); u.push([255, 0].to_vec()); println(u[0][0]); }\n",
        "2 7 2\n255\n",
    );
}

#[test]
fn an_out_of_range_literal_is_still_refused() {
    let (ok, out) = check(
        "fn main() { let mut u: Vec[Vec[u8]] = Vec.new(); u.push([256].to_vec()); println(u.len()); }\n",
    );
    assert!(
        !ok && out.contains("integer literal 256 out of range for 'u8'"),
        "{out}"
    );
}
