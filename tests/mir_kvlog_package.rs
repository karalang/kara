//! The kvlog app (kara-katas apps/lib/kvlog) as a pin: an embedded
//! key-value store written as a library package with its own tests
//! (`tests/fixtures/kvlog/kvlog`) and a program that depends on it by path
//! and crashes it on purpose (`kvlog_demo`). Both were mended from a
//! Rust-shaped draft by `karac fix` alone. The program's output is its
//! Python mirror's (`expected.out`) on the MIR interpreter, the JIT and a
//! built binary, at one worker and four; a build linked with AddressSanitizer
//! finds no leak; and the library's twelve tests pass on both `karac test`
//! executors.

#![cfg(feature = "llvm")]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// A copy of both packages in a scratch directory, removed on drop: the
/// program and the tests write their stores in the working directory.
struct Packages(PathBuf);

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let p = e.path();
        if p.is_dir() {
            copy_tree(&p, &to.join(e.file_name()));
        } else {
            std::fs::copy(&p, to.join(e.file_name())).unwrap();
        }
    }
}

impl Packages {
    fn new(tag: &str) -> Packages {
        let dir = std::env::temp_dir().join(format!("karac-kvlog-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/kvlog");
        copy_tree(&from, &dir);
        Packages(dir)
    }

    fn demo(&self) -> PathBuf {
        self.0.join("kvlog_demo")
    }
}

impl Drop for Packages {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn want() -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/kvlog/expected.out"),
    )
    .unwrap()
}

fn karac(dir: &Path, threads: &str, envs: &[(&str, &str)], args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .env("KARAC_THREADS", threads)
        .env_remove("KARAC_TEST_JIT")
        .envs(envs.iter().copied())
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn linked_or_skip(out: &Output) -> bool {
    let err = String::from_utf8_lossy(&out.stderr);
    if err.contains("Linker failed") || err.contains("Symbols not found") {
        let _ = common::link_or_skip(Err(err.into_owned()));
        return false;
    }
    true
}

#[test]
fn kvlog_demo_matches_its_mirror_on_run_and_build() {
    let pkgs = Packages::new("run");
    let want = want();
    for threads in ["1", "4"] {
        for lane in [&["run", "--interp"][..], &["run"][..]] {
            let out = karac(&pkgs.demo(), threads, &[], lane);
            if !linked_or_skip(&out) {
                return;
            }
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                want,
                "{lane:?} at KARAC_THREADS={threads}, stderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    let build = karac(&pkgs.demo(), "1", &[], &["build"]);
    if !linked_or_skip(&build) {
        return;
    }
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let exe = pkgs.demo().join("dist/native/kvlog_demo");
    for threads in ["1", "4"] {
        let out = Command::new(&exe)
            .env("KARAC_THREADS", threads)
            .current_dir(&pkgs.0)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            want,
            "built binary at KARAC_THREADS={threads}"
        );
    }
}

/// Whether `cc -fsanitize=address` links and runs here.
fn asan_available(scratch: &Path) -> bool {
    if std::env::var_os("KARAC_SKIP_ASAN_TESTS").is_some() {
        return false;
    }
    let c = scratch.join("probe.c");
    let exe = scratch.join("probe");
    std::fs::write(&c, "int main(void){return 0;}\n").unwrap();
    Command::new("cc")
        .arg("-fsanitize=address")
        .arg(&c)
        .arg("-o")
        .arg(&exe)
        .status()
        .is_ok_and(|s| s.success())
        && Command::new(&exe).status().is_ok_and(|s| s.success())
}

/// The ASan runtime linked into the built program (its allocator and
/// LeakSanitizer; the code itself is not instrumented): no leak and no bad
/// free over the whole crash script.
#[test]
fn kvlog_demo_built_with_the_asan_runtime_reports_nothing() {
    let pkgs = Packages::new("asan");
    if !asan_available(&pkgs.0) {
        eprintln!("skipping: no ASan-capable cc");
        return;
    }
    let build = karac(
        &pkgs.demo(),
        "1",
        &[("KARAC_LINK_ARGS", "-fsanitize=address")],
        &["build", "-O0"],
    );
    if !linked_or_skip(&build) {
        return;
    }
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let exe = pkgs.demo().join("dist/native/kvlog_demo");
    let want = want();
    for threads in ["1", "4"] {
        let out = Command::new(&exe)
            .env("KARAC_THREADS", threads)
            .env("ASAN_OPTIONS", "detect_leaks=1")
            .current_dir(&pkgs.0)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).as_ref()
            ),
            (Some(0), want.as_str()),
            "at KARAC_THREADS={threads}, stderr:\n{err}"
        );
        assert!(!err.contains("Sanitizer"), "{err}");
    }
}

#[test]
fn kvlog_library_tests_pass_on_both_executors() {
    let pkgs = Packages::new("test");
    let lib = pkgs.0.join("kvlog");
    for lane in [&["test"][..], &["test", "--interp"][..]] {
        let out = karac(&lib, "1", &[], lane);
        if !linked_or_skip(&out) {
            return;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("\"type\":\"summary\",\"total\":12,\"passed\":12,\"failed\":0"),
            "{lane:?}: {stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
