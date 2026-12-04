//! A generic function named as a value owes its bounds as a call does, on
//! what its use solves the parameters to (B-2026-12-04-71, design.md §
//! Function values): a free function, a library built-in's wrapper
//! (`assert_eq`), an impl's method and associated function, and a method's
//! own generic parameters.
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
    let dir = std::env::temp_dir().join(format!("karac-fnvalbounds-{}-{n}", std::process::id()));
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

const TYPES: &str = "struct Foo {
    x: i64,
}
struct Wrap[T] {
    v: T,
}
impl[T: PartialEq] Wrap[T] {
    fn same(self, o: ref T) -> bool {
        self.v == o
    }
    fn make(v: own T) -> Wrap[T] {
        Wrap { v: v }
    }
}
struct K {}
impl K {
    fn eqq[T: PartialEq](a: T, b: T) -> bool {
        a == b
    }
}
fn eqq[T: PartialEq + Debug](a: T, b: T) {
    assert_eq(a, b)
}
";

fn refused(body: &str, col: usize) {
    let src = format!("{TYPES}fn main() {{\n{body}\n}}\n");
    let err = check_errors(&src);
    let line = TYPES.lines().count() + 2;
    assert!(
        err.contains("E0200")
            && err
                .contains("`T: PartialEq` is not satisfied; `Foo` does not implement `PartialEq`")
            && err.contains(&format!(":{line}:{col}:")),
        "{err}"
    );
}

#[test]
fn a_generic_fn_value_owes_its_bounds() {
    refused("    let a: Fn(Foo, Foo) with panics = eqq;", 39);
}

#[test]
fn a_builtin_value_owes_its_bounds() {
    refused("    let a: Fn(Foo, Foo) with panics = assert_eq;", 39);
}

#[test]
fn a_method_value_owes_its_own_bounds() {
    refused("    let f: Fn(Foo, Foo) -> bool = K.eqq;", 35);
}

#[test]
fn an_impl_method_value_owes_the_impl_bounds() {
    refused("    let s: Fn(Wrap[Foo], ref Foo) -> bool = Wrap.same;", 45);
    refused("    let m: Fn(own Foo) -> Wrap[Foo] = Wrap.make;", 39);
}

#[test]
fn values_whose_bounds_hold_run() {
    let src = format!(
        "#[derive(PartialEq, Debug)]\n{TYPES}fn apply[T](f: Fn(T, T) with panics, a: T, b: T) with panics {{
    f(a, b)
}}
fn main() {{
    let a: Fn(Foo, Foo) with panics = eqq;
    a(Foo {{ x: 1 }}, Foo {{ x: 1 }});
    apply(eqq, 2, 2);
    apply(assert_eq, \"s\", \"s\");
    let f: Fn(Foo, Foo) -> bool = K.eqq;
    println(f\"{{f(Foo {{ x: 1 }}, Foo {{ x: 2 }})}}\");
    let m: Fn(own Foo) -> Wrap[Foo] = Wrap.make;
    let s: Fn(Wrap[Foo], ref Foo) -> bool = Wrap.same;
    println(f\"{{s(m(Foo {{ x: 2 }}), Foo {{ x: 2 }})}}\");
}}
"
    );
    runs(&src, "false\ntrue\n");
}
