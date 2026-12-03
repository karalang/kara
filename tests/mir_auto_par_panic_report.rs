//! B-2026-12-03-63: when several chunks of an auto-parallelized reduction
//! panic at once, the process must still report the panic. The first panic
//! to begin writes `runtime error: ..` and its place and exits; a second
//! panic on another thread used to exit 101 at once, sometimes before the
//! first had written anything, so the program ended with an empty standard
//! error (24 of 600 runs in the probe, 63 of 600 measured at 34b3b3eee0 with
//! six runs at a time). A later panic on another thread now waits for the
//! first one's exit.
//!
//! The fault depends on the schedule, so the pin runs the binary 600 times,
//! six at a time, with standard error piped, as the probe did.

#![cfg(feature = "llvm")]

mod common;

use std::path::PathBuf;
use std::process::Command;

// The divisor is 0 once every 1009 elements, so many chunks of the second
// loop divide by zero; the first, quiet reduction brings the pool up.
const SRC: &str = r#"fn mix(x: i64, k: i64) -> i64 { (x * 31 + k * 17) % 1009 - 504 }
fn main() {
    let z = (env.args().len() as i64) - 1;
    let d: Vec[i64] = (0..200000 + z).map(|x| (x * 31 + 37) % 1521 - 683).collect();
    let mut a: i64 = 3;
    for i in 0..d.len() { a = a + d[i]; }
    println(f"a={a}");
    let mut s: i64 = 0;
    for i in 0..d.len() { s += 100000 / (mix(d[i], 1) - (-127)); }
    println(f"s={s}");
}
"#;

fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-auto-par-panic-report-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.kara"), SRC).unwrap();
    dir
}

#[test]
fn mir_auto_par_panicking_chunks_always_report_the_panic() {
    let dir = scratch();
    let exe = dir.join("main.out");
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .env_remove("KARAC_AUTO_PAR")
        .env("KARAC_AUTO_PAR_SIZE", "0")
        .env("KARAC_AUTO_PAR_DEBUG", "1")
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
    let debug = String::from_utf8_lossy(&out.stderr);
    assert!(
        debug.contains("auto-par: reductions:") && debug.contains("main@9"),
        "the panicking loop is no longer a parallel reduction, so this pins nothing:\n{debug}"
    );
    let runs = 600;
    let next = std::sync::atomic::AtomicUsize::new(0);
    let bad = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..6 {
            s.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= runs {
                    break;
                }
                let threads = ["2", "4", "8"][i % 3];
                let r = Command::new(&exe)
                    .env("KARAC_THREADS", threads)
                    .output()
                    .unwrap();
                let err = String::from_utf8_lossy(&r.stderr).to_string();
                let stdout = String::from_utf8_lossy(&r.stdout).to_string();
                if r.status.code() != Some(101)
                    || stdout != "a=15392864\n"
                    || !err.starts_with("runtime error: division by zero\n  at ")
                    || !err.contains("main.kara:9:")
                {
                    bad.lock()
                        .unwrap()
                        .push(format!("run {i} (KARAC_THREADS={threads}): exit {:?}, stdout {stdout:?}, stderr {err:?}", r.status.code()));
                }
            });
        }
    });
    let bad = bad.into_inner().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        bad.is_empty(),
        "{} of {runs} runs did not report the panic:\n{}",
        bad.len(),
        bad.iter().take(10).cloned().collect::<Vec<_>>().join("\n")
    );
}
