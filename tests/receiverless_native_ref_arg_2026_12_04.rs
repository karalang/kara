//! A receiverless library native (`Vec.filled`, `Vec.with_capacity`)
//! called with a closure's `ref i64` parameter reads the number through, as
//! a method native's argument does (B-2026-11-08-50). `moduli.iter().map(|m|
//! Vec.filled(m, 0))` stopped the interpreter with "call of unknown
//! function Vec[i64].filled" and panicked the LLVM backend in `int_arg`
//! (kata 3448).
//!
//! Each program runs under the interpreter and, with the backend, is built
//! and run.

//! built and run.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(feature = "llvm")]
mod common;

fn scratch(src: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("karac-refnative-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.kara"), src).unwrap();
    dir
}

fn karac(dir: &PathBuf, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg("main.kara")
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// Checks `src` clean and runs it under the interpreter, then (with the
/// backend) builds and runs it; both must print `expected`.
fn runs(src: &str, expected: &str) {
    let dir = scratch(src);
    let c = karac(&dir, &["check"]);
    let err = String::from_utf8_lossy(&c.stderr);
    assert!(c.status.success() && !err.contains("error"), "{err}");
    let r = karac(&dir, &["__mir-run"]);
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(String::from_utf8_lossy(&r.stdout), expected, "interpreter");
    #[cfg(feature = "llvm")]
    {
        let built = Command::new(env!("CARGO_BIN_EXE_karac"))
            .args(["build", "main.kara", "-o", "prog"])
            .current_dir(&dir)
            .output()
            .unwrap();
        if common::build_or_skip(&built).is_some() {
            let out = Command::new(dir.join("prog"))
                .current_dir(&dir)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&out.stdout), expected, "build");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_closure_ref_number_reaches_a_receiverless_native_as_its_value() {
    runs(
        r#"fn main() {
    let moduli = [3, 1, 2];
    let keys: Vec[Vec[i64]] = moduli.iter().map(|m| Vec.filled(m, 0)).collect();
    println(f"{keys}");
    let caps: Vec[i64] = moduli.iter().map(|m| {
        let mut v: Vec[i64] = Vec.with_capacity(m);
        v.push(m);
        v.len()
    }).collect();
    println(f"{caps}");
    let fills: Vec[Vec[i64]] = moduli.iter().map(|m| Vec.filled(2, m)).collect();
    println(f"{fills}");
}
"#,
        "[[0, 0, 0], [0], [0, 0]]\n[1, 1, 1]\n[[3, 3], [1, 1], [2, 2]]\n",
    );
}
