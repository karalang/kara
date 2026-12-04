//! B-2026-12-03-64, core-semantics §11.9 "Except inside cleanup": the body
//! of a `defer`, an `errdefer` or a `drop` runs to completion, and its waits
//! are not cancellation points. A cancel that lands in one takes effect at
//! the task's next wait after it, and with none left, completion wins.
//!
//! Before, a `TaskGroup.cancel()` that landed while a finished task's
//! `defer` waited on a contended `Mutex` tore the task down there: its push
//! was lost and `try_join` gave `Err(Cancelled)`. In a suspending `drop`
//! body the callee's lock was torn down under the body, which went on with
//! no guard: the build segfaulted and the interpreter read an
//! uninitialized value. Each program below holds the lock in `main` across
//! the cancel, so the cancel always lands in the cleanup's wait; before the
//! fix every run failed, on the interpreter and built.
//!
//! The programs are the §11.9 cells of `conformance/core_c8_c9`.

#[cfg(feature = "llvm")]
mod common;

#[cfg(feature = "llvm")]
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

const CELLS: [(&str, &str, &str); 3] = [
    (
        "defer",
        include_str!("../conformance/core_c8_c9/t_cancel_inside_cleanup_defer.kara"),
        include_str!("../conformance/core_c8_c9/t_cancel_inside_cleanup_defer.out"),
    ),
    (
        "errdefer",
        include_str!("../conformance/core_c8_c9/t_cancel_inside_cleanup_errdefer.kara"),
        include_str!("../conformance/core_c8_c9/t_cancel_inside_cleanup_errdefer.out"),
    ),
    (
        "drop",
        include_str!("../conformance/core_c8_c9/t_cancel_inside_cleanup_drop.kara"),
        include_str!("../conformance/core_c8_c9/t_cancel_inside_cleanup_drop.out"),
    ),
];

fn scratch(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-cancel-inside-cleanup-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.kara"), src).unwrap();
    dir
}

fn check_runs(tag: &str, want: &str, run: impl Fn(usize) -> std::process::Output + Sync) {
    let runs = 60;
    let next = std::sync::atomic::AtomicUsize::new(0);
    let bad = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..6 {
            s.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= runs {
                    break;
                }
                let out = run(i);
                let got = String::from_utf8_lossy(&out.stdout).to_string();
                if !out.status.success() || got != want {
                    bad.lock().unwrap().push(format!(
                        "run {i}: {:?}\n{got}{}",
                        out.status.code(),
                        String::from_utf8_lossy(&out.stderr)
                    ));
                }
            });
        }
    });
    let bad = bad.into_inner().unwrap();
    assert!(
        bad.is_empty(),
        "{tag}: {} of {runs} runs differ:\n{}",
        bad.len(),
        bad.iter().take(3).cloned().collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn cancel_inside_cleanup_completes_on_the_interpreter() {
    for (tag, src, want) in CELLS {
        let dir = scratch(&format!("interp-{tag}"), src);
        let file = dir.join("main.kara");
        check_runs(tag, want, |_| {
            Command::new(env!("CARGO_BIN_EXE_karac"))
                .arg("__mir-run")
                .arg(&file)
                .output()
                .unwrap()
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(feature = "llvm")]
#[test]
fn cancel_inside_cleanup_completes_built() {
    for (tag, src, want) in CELLS {
        let dir = scratch(&format!("build-{tag}"), src);
        let exe = dir.join("main.out");
        let out = Command::new(env!("CARGO_BIN_EXE_karac"))
            .current_dir(&dir)
            .arg("build")
            .arg("main.kara")
            .arg("-o")
            .arg(&exe)
            .output()
            .unwrap();
        if common::build_or_skip(&out).is_none() {
            return;
        }
        let exe: &Path = &exe;
        check_runs(tag, want, |i| {
            Command::new(exe)
                .env("KARAC_THREADS", ["1", "2", "4", "8"][i % 4])
                .output()
                .unwrap()
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
