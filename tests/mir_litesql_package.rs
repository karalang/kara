//! The litesql app (kara-katas apps/lib/litesql) as a pin: an SQLite
//! binding over C FFI written as a library package with its own tests
//! (`tests/fixtures/litesql/litesql`) and a program that depends on it by
//! path (`litesql_demo`). Both were mended from a Rust-shaped draft by
//! `karac fix` alone. The program's output is its Python mirror's
//! (`expected.out`) on the MIR interpreter, the JIT and a built binary, at
//! one worker and four; a build linked with AddressSanitizer finds no leak;
//! and the library's ten tests pass on both `karac test` executors. The
//! library's `[link]` table names `sqlite3`, which the program links through
//! it (design.md § Linking foreign libraries).
//!
//! Every test skips, saying so, where libsqlite3 cannot be linked.

#![cfg(feature = "llvm")]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// A copy of both packages in a scratch directory, removed on drop: the
/// program writes its database in the working directory.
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
        let dir = std::env::temp_dir().join(format!("karac-litesql-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/litesql");
        copy_tree(&from, &dir);
        Packages(dir)
    }

    fn demo(&self) -> PathBuf {
        self.0.join("litesql_demo")
    }
}

impl Drop for Packages {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Whether a C program links and runs against libsqlite3 here; the reason
/// is printed when it does not.
fn sqlite_available(scratch: &Path) -> bool {
    let c = scratch.join("sqlite_probe.c");
    let exe = scratch.join("sqlite_probe");
    std::fs::write(
        &c,
        "int sqlite3_libversion_number(void);\n\
         int main(void) { return sqlite3_libversion_number() > 0 ? 0 : 1; }\n",
    )
    .unwrap();
    let ok = Command::new("cc")
        .arg(&c)
        .arg("-o")
        .arg(&exe)
        .arg("-lsqlite3")
        .status()
        .is_ok_and(|s| s.success())
        && Command::new(&exe).status().is_ok_and(|s| s.success());
    if !ok {
        eprintln!("skipping: libsqlite3 is not installed here (`cc -lsqlite3` does not link)");
    }
    ok
}

fn want() -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/litesql/expected.out"),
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
    if err.contains("undefined reference to `karac_") || err.contains("Symbols not found: [ karac_")
    {
        let _ = common::link_or_skip(Err(err.into_owned()));
        return false;
    }
    true
}

#[test]
fn litesql_demo_matches_its_mirror_on_run_and_build() {
    let pkgs = Packages::new("run");
    if !sqlite_available(&pkgs.0) {
        return;
    }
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
    let exe = pkgs.demo().join("dist/native/litesql_demo");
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
/// free across every C call the demo makes.
#[test]
fn litesql_demo_built_with_the_asan_runtime_reports_nothing() {
    let pkgs = Packages::new("asan");
    if !sqlite_available(&pkgs.0) {
        return;
    }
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
    let exe = pkgs.demo().join("dist/native/litesql_demo");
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
fn litesql_library_tests_pass_on_both_executors() {
    let pkgs = Packages::new("test");
    if !sqlite_available(&pkgs.0) {
        return;
    }
    let lib = pkgs.0.join("litesql");
    for lane in [&["test"][..], &["test", "--interp"][..]] {
        let out = karac(&lib, "1", &[], lane);
        if !linked_or_skip(&out) {
            return;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("\"type\":\"summary\",\"total\":10,\"passed\":10,\"failed\":0"),
            "{lane:?}: {stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn litesql_checks_clean_with_its_effects_inferred() {
    let pkgs = Packages::new("check");
    for dir in [pkgs.0.join("litesql"), pkgs.demo()] {
        let out = karac(&dir, "1", &[], &["check"]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{}: {err}", dir.display());
        assert!(
            !err.lines().any(|l| l.starts_with("error")),
            "{}: {err}",
            dir.display()
        );
    }
}
