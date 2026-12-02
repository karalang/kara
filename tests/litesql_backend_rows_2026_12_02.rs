//! The backend gaps the litesql app (kara-katas apps/lib/litesql) found, on
//! the MIR interpreter, the JIT and a built binary:
//!
//! - A dependency's `[link]` table joins the program's (review-thread ruling
//!   2026-12-02, design.md § Linking foreign libraries): the root's libraries
//!   first, then each package's before those of the packages it depends on,
//!   with a dependency's `search-paths` resolved against its own root. A
//!   library that cannot be found names the dependency that asked for it.
//! - The pointer of an empty `Vec` or `Str` is not null, as C expects of a
//!   zero-length buffer (SQLite binds a null blob pointer as NULL).
//! - `to_cstring` on a `Str` view compiles, as it runs.
//!
//! The link tests skip, saying so, where `cc` cannot build a library.

#![cfg(feature = "llvm")]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str, files: &[(&str, &str)]) -> Scratch {
        let d = std::env::temp_dir().join(format!(
            "karac-litesql-backend-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        for (path, text) in files {
            let p = d.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        Scratch(d)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn karac(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .env("KARAC_THREADS", "1")
        .env_remove("KARAC_TEST_JIT")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// False when the link failed on a `karac_` symbol (a stale runtime archive
/// or runner), which `common::link_or_skip` reports.
fn linked_or_skip(out: &Output) -> bool {
    let err = text(&out.stderr);
    if err.contains("undefined reference to `karac_") || err.contains("Symbols not found: [ karac_")
    {
        let _ = common::link_or_skip(Err(err));
        return false;
    }
    true
}

/// Runs `cc` with `args` in `dir`; false, saying so, when it fails.
fn cc(dir: &Path, args: &[&str]) -> bool {
    let ok = Command::new("cc")
        .current_dir(dir)
        .args(args)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("skipping: `cc {}` failed here", args.join(" "));
    }
    ok
}

fn ar(dir: &Path, lib: &str, obj: &str) -> bool {
    let ok = Command::new("ar")
        .current_dir(dir)
        .args(["rcs", lib, obj])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("skipping: `ar` failed here");
    }
    ok
}

const KBASE_TOML: &str = "[package]
name = \"kbase\"
version = \"0.1.0\"
public_effects = \"inferred\"

[link]
libs = [\"kbase\"]
search-paths = [\"native\"]
";

const KBASE_LIB: &str = "unsafe extern \"C\" {
    fn kbase_twice(n: i32) -> i32;
}

pub fn twice(n: i32) -> i32 {
    // Safety: kbase_twice reads only its argument.
    unsafe { kbase_twice(n) }
}
";

#[test]
fn a_dependency_link_table_reaches_run_jit_and_build() {
    let s = Scratch::new(
        "shared",
        &[
            ("kbase/kara.toml", KBASE_TOML),
            ("kbase/src/lib.kara", KBASE_LIB),
            (
                "kbase/native/kbase.c",
                "int kbase_twice(int n) { return 2 * n; }\n",
            ),
            (
                "app/kara.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nkbase = { path = \"../kbase\" }\n",
            ),
            (
                "app/src/main.kara",
                "import kbase.twice;\n\nfn main() {\n    println(f\"{twice(21)}\");\n}\n",
            ),
        ],
    );
    let native = s.0.join("kbase/native");
    if !cc(
        &native,
        &["-shared", "-fPIC", "kbase.c", "-o", "libkbase.so"],
    ) {
        return;
    }
    let app = s.0.join("app");
    for lane in [&["run", "--interp"][..], &["run"][..]] {
        let out = karac(&app, lane);
        if !linked_or_skip(&out) {
            return;
        }
        assert_eq!(text(&out.stdout), "42\n", "{lane:?}: {}", text(&out.stderr));
    }
    let build = karac(&app, &["build"]);
    if !linked_or_skip(&build) {
        return;
    }
    assert!(build.status.success(), "{}", text(&build.stderr));
    // A built binary finds the library the way the loader does.
    let out = Command::new(app.join("dist/native/app"))
        .env("LD_LIBRARY_PATH", &native)
        .output()
        .unwrap();
    assert_eq!(text(&out.stdout), "42\n", "{}", text(&out.stderr));
}

/// `smid`'s archive calls into `sbase`'s, and the program names neither C
/// function itself, so the link succeeds only with `-lsmid` before `-lsbase`:
/// a package's libraries before those of the package it depends on.
#[test]
fn a_package_links_before_the_packages_it_depends_on() {
    let s = Scratch::new(
        "order",
        &[
            (
                "sbase/kara.toml",
                "[package]\nname = \"sbase\"\nversion = \"0.1.0\"\n\n[link]\nlibs = [\"sbase\"]\nsearch-paths = [\"native\"]\n",
            ),
            ("sbase/src/lib.kara", "pub const SCALE: i32 = 2;\n"),
            (
                "sbase/native/sbase.c",
                "int sbase_twice(int n) { return 2 * n; }\n",
            ),
            (
                "smid/kara.toml",
                "[package]\nname = \"smid\"\nversion = \"0.1.0\"\npublic_effects = \"inferred\"\n\n[dependencies]\nsbase = { path = \"../sbase\" }\n\n[link]\nlibs = [\"smid\"]\nsearch-paths = [\"native\"]\n",
            ),
            (
                "smid/src/lib.kara",
                "import sbase.SCALE;\n\nunsafe extern \"C\" {\n    fn smid_quad(n: i32) -> i32;\n}\n\npub fn quad(n: i32) -> i32 {\n    // Safety: smid_quad reads only its argument.\n    let q = unsafe { smid_quad(n) };\n    q / SCALE * SCALE\n}\n",
            ),
            (
                "smid/native/smid.c",
                "int sbase_twice(int);\nint smid_quad(int n) { return sbase_twice(sbase_twice(n)); }\n",
            ),
            (
                "app/kara.toml",
                "[package]\nname = \"sapp\"\nversion = \"0.1.0\"\n\n[dependencies]\nsmid = { path = \"../smid\" }\n",
            ),
            (
                "app/src/main.kara",
                "import smid.quad;\n\nfn main() {\n    println(f\"{quad(10)}\");\n}\n",
            ),
        ],
    );
    for p in ["sbase", "smid"] {
        let native = s.0.join(p).join("native");
        let (c, o, a) = (format!("{p}.c"), format!("{p}.o"), format!("lib{p}.a"));
        if !cc(&native, &["-c", &c, "-o", &o]) || !ar(&native, &a, &o) {
            return;
        }
    }
    let app = s.0.join("app");
    let build = karac(&app, &["build"]);
    if !linked_or_skip(&build) {
        return;
    }
    assert!(build.status.success(), "{}", text(&build.stderr));
    let out = Command::new(app.join("dist/native/sapp")).output().unwrap();
    assert_eq!(text(&out.stdout), "40\n", "{}", text(&out.stderr));
}

#[test]
fn a_missing_dependency_library_names_the_dependency() {
    let s = Scratch::new(
        "missing",
        &[
            (
                "kgone/kara.toml",
                "[package]\nname = \"kgone\"\nversion = \"0.1.0\"\npublic_effects = \"inferred\"\n\n[link]\nlibs = [\"kara_no_such_lib\"]\n",
            ),
            (
                "kgone/src/lib.kara",
                "unsafe extern \"C\" {\n    fn kgone_value() -> i32;\n}\n\npub fn value() -> i32 {\n    // Safety: kgone_value takes nothing and returns a number.\n    unsafe { kgone_value() }\n}\n",
            ),
            (
                "app/kara.toml",
                "[package]\nname = \"gapp\"\nversion = \"0.1.0\"\n\n[dependencies]\nkgone = { path = \"../kgone\" }\n",
            ),
            (
                "app/src/main.kara",
                "import kgone.value;\n\nfn main() {\n    println(f\"{value()}\");\n}\n",
            ),
        ],
    );
    let app = s.0.join("app");
    for lane in [&["run", "--interp"][..], &["run"][..]] {
        let out = karac(&app, lane);
        if !linked_or_skip(&out) {
            return;
        }
        let err = text(&out.stderr);
        assert!(!out.status.success(), "{lane:?}: {err}");
        assert!(
            err.contains(
                "cannot load the library `kara_no_such_lib` that the dependency `kgone`'s [link] table names"
            ),
            "{lane:?}: {err}"
        );
    }
    let build = karac(&app, &["build"]);
    if !linked_or_skip(&build) {
        return;
    }
    let err = text(&build.stderr);
    assert!(!build.status.success(), "{err}");
    assert!(
        err.contains(
            "(the library `kara_no_such_lib` is named by the dependency `kgone`'s [link] table)"
        ),
        "{err}"
    );
}

#[test]
fn empty_buffers_have_non_null_pointers_and_str_views_make_c_strings() {
    let s = Scratch::new(
        "ptrs",
        &[(
            "main.kara",
            "fn c_len(s: Str) -> i64 {\n    let c = s.to_cstring().unwrap();\n    c.as_bytes().len()\n}\n\nfn main() {\n    let v: Vec[u8] = Vec.new();\n    let w: Vec[i64] = Vec.new();\n    let e: Str = \"\";\n    println(f\"{v.as_ptr().is_null()} {w.as_ptr().is_null()} {e.as_ptr().is_null()}\");\n    println(f\"{c_len(\"four\")} {c_len(\"seven\".to_string()[1..])}\");\n}\n",
        )],
    );
    let want = "false false false\n4 4\n";
    for lane in [
        &["run", "--interp", "main.kara"][..],
        &["run", "main.kara"][..],
    ] {
        let out = karac(&s.0, lane);
        if !linked_or_skip(&out) {
            return;
        }
        assert_eq!(text(&out.stdout), want, "{lane:?}: {}", text(&out.stderr));
    }
    let build = karac(&s.0, &["build", "main.kara"]);
    if !linked_or_skip(&build) {
        return;
    }
    assert!(build.status.success(), "{}", text(&build.stderr));
    let out = Command::new(s.0.join("main")).output().unwrap();
    assert_eq!(text(&out.stdout), want);
}
