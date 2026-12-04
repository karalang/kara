//! The built-in free functions named as values (B-2026-12-04-40,
//! design.md § Function values): `assert`, `assert_eq`, `assert_ne`,
//! `panic`, `todo`, `unreachable` and the `print` family. Each is the library's
//! `method_value__{name}` wrapper, which calls the built-in, and its value
//! carries the built-in's effects. A local of the name still shadows it.
//!
//! Each running program is run under the interpreter and, with the backend,
//! built and run.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(feature = "llvm")]
mod common;

fn scratch(src: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("karac-builtinfnval-{}-{n}", std::process::id()));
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

fn check_errors(src: &str) -> String {
    let dir = scratch(src);
    let c = karac(&dir, &["check"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!c.status.success(), "checked clean:\n{src}");
    String::from_utf8_lossy(&c.stderr).into_owned()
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

/// Checks `src` clean, then runs it on each backend, which must fail with
/// a stderr naming `message` after printing `expected`.
fn panics(src: &str, expected: &str, message: &str) {
    let dir = scratch(src);
    let c = karac(&dir, &["check"]);
    let err = String::from_utf8_lossy(&c.stderr);
    assert!(c.status.success() && !err.contains("error"), "{err}");
    let r = karac(&dir, &["__mir-run"]);
    let err = String::from_utf8_lossy(&r.stderr);
    assert!(!r.status.success() && err.contains(message), "{err}");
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
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success() && err.contains(message), "{err}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), expected, "build");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn assert_as_a_value_runs_and_panics() {
    panics(
        "fn main() {\n    let f: Fn(bool) with panics = assert;\n    f(true);\n    println(\"ok\");\n    f(1 > 2);\n    println(\"unreached\");\n}\n",
        "ok\n",
        "assertion failed",
    );
}

#[test]
fn the_print_family_and_asserts_as_values_run() {
    runs(
        r#"fn each(xs: ref Vec[Str], f: Fn(Str) with writes(Stdout)) with writes(Stdout) {
    for x in xs.iter() {
        f(x)
    }
}

fn main() {
    let mut xs: Vec[Str] = Vec.new();
    xs.push("a");
    xs.push("b");
    each(xs, println);
    each(xs, print);
    println("");
    let e: Fn(Str) with writes(Stderr) = eprintln;
    e("to stderr");
    let a: Fn(i64, i64) with panics = assert_eq;
    a(2, 2);
    let n: Fn(String, String) with panics = assert_ne;
    n("x".to_string(), "y".to_string());
    println("done");
}
"#,
        "a\nb\nab\ndone\n",
    );
}

#[test]
fn panic_todo_and_unreachable_as_values_panic() {
    panics(
        "fn main() {\n    let p: Fn(Str) -> Never with panics = panic;\n    println(\"before\");\n    p(\"boom\");\n}\n",
        "before\n",
        "boom",
    );
    panics(
        "fn main() {\n    let u: Fn() -> Never with panics = unreachable;\n    let t: Fn() -> Never with panics = todo;\n    if 1 > 2 {\n        u()\n    }\n    t()\n}\n",
        "",
        "not yet implemented",
    );
}

#[test]
fn a_builtin_value_carries_its_effects() {
    let err = check_errors(
        "fn each(f: Fn(Str) with writes(Stdout)) with writes(Stdout) {\n    f(\"x\")\n}\nfn main() {\n    each(eprintln);\n}\n",
    );
    assert!(
        err.contains("E0404") && err.contains("writes(Stderr)"),
        "{err}"
    );
}

#[test]
fn a_local_named_like_a_builtin_shadows_it() {
    runs(
        "fn main() {\n    let assert = 3;\n    let println = |s: Str| print(f\"<{s}>\");\n    println(f\"{assert}\");\n    print(\"\\n\");\n}\n",
        "<3>\n",
    );
}

#[test]
fn dbg_is_still_refused_as_a_value() {
    // `dbg` prints its call's source text and line, which a value has none
    // of, so it stays call-only.
    let err = check_errors("fn main() {\n    let d = dbg;\n}\n");
    assert!(err.contains("E0100") && err.contains("`dbg`"), "{err}");
}
