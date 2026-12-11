//! B-2026-12-03-90: `karac run` and `karac run --interp` open a `[link]`
//! library the way the linker finds it for `karac build`. A development
//! `lib<name>.so` that is a GNU ld script (glibc's `libm.so`) opens the
//! shared objects its `GROUP`/`INPUT` names, a library whose only file is
//! the versioned runtime name (`lib<name>.so.0`) opens by that name, and a
//! library that opens nowhere reports every attempt, not only the last.
//!
//! The tests that build a library skip, saying so, where `cc` cannot.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str, files: &[(&str, &str)]) -> Scratch {
        let d = std::env::temp_dir().join(format!("karac-ld-script-{tag}-{}", std::process::id()));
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
        .env_remove("LD_LIBRARY_PATH")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// False when a link failed on a `karac_` symbol (a stale runtime archive
/// or runner), which `common::link_or_skip` reports.
#[cfg(feature = "llvm")]
fn linked_or_skip(out: &Output) -> bool {
    let err = text(&out.stderr);
    if err.contains("undefined reference to `karac_") || err.contains("Symbols not found: [ karac_")
    {
        let _ = common::link_or_skip(Err(err));
        return false;
    }
    true
}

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

/// A library package whose `[link]` table is `link`, binding `lcos` to C's
/// `cos`, and an app that prints `lcos(0.0)`.
fn libm_packages(tag: &str, link: &str) -> Scratch {
    Scratch::new(
        tag,
        &[
            ("lib/kara.toml", &format!("[package]\nname = \"lib\"\nversion = \"0.1.0\"\n\n[link]\n{link}")),
            (
                "lib/src/lib.kara",
                "unsafe extern \"C\" {\n    pure fn cos(x: f64) -> f64;\n}\n\npub fn lcos(x: f64) -> f64 {\n    // Safety: cos reads only its argument.\n    unsafe { cos(x) }\n}\n",
            ),
            (
                "app/kara.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nlib = { path = \"../lib\" }\n",
            ),
            ("app/src/main.kara", "import lib.lcos;\n\nfn main() {\n    println(f\"{lcos(0.0)}\");\n}\n"),
        ],
    )
}

/// A package linking `libs = [name]` from `native/`, calling `twice`.
fn twice_packages(tag: &str, name: &str) -> Scratch {
    Scratch::new(
        tag,
        &[
            (
                "lib/kara.toml",
                &format!("[package]\nname = \"lib\"\nversion = \"0.1.0\"\n\n[link]\nlibs = [\"{name}\"]\nsearch-paths = [\"native\"]\n"),
            ),
            (
                "lib/src/lib.kara",
                "unsafe extern \"C\" {\n    pure fn twice_it(n: i32) -> i32;\n}\n\npub fn twice(n: i32) -> i32 {\n    // Safety: twice_it reads only its argument.\n    unsafe { twice_it(n) }\n}\n",
            ),
            ("lib/native/twice.c", "int twice_it(int n) { return 2 * n; }\n"),
            (
                "app/kara.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nlib = { path = \"../lib\" }\n",
            ),
            ("app/src/main.kara", "import lib.twice;\n\nfn main() {\n    println(f\"{twice(21)}\");\n}\n"),
        ],
    )
}

#[cfg(unix)]
#[test]
fn libm_whose_dev_file_is_an_ld_script_runs_interpreted() {
    let s = libm_packages("libm-interp", "libs = [\"m\"]\n");
    let out = karac(&s.0.join("app"), &["run", "--interp"]);
    assert_eq!(text(&out.stdout), "1.0\n", "{}", text(&out.stderr));
}

#[cfg(feature = "llvm")]
#[test]
fn libm_whose_dev_file_is_an_ld_script_runs_on_the_jit_and_builds() {
    let s = libm_packages("libm-jit", "libs = [\"m\"]\n");
    let app = s.0.join("app");
    let out = karac(&app, &["run"]);
    if !linked_or_skip(&out) {
        return;
    }
    assert_eq!(text(&out.stdout), "1.0\n", "{}", text(&out.stderr));
    let build = karac(&app, &["build"]);
    if !linked_or_skip(&build) {
        return;
    }
    assert!(build.status.success(), "{}", text(&build.stderr));
    let out = Command::new(app.join("dist/native/app")).output().unwrap();
    assert_eq!(text(&out.stdout), "1.0\n", "{}", text(&out.stderr));
}

/// A search path's `lib<name>.so` that is an ld script naming the real
/// object by a relative name opens that object from the script's directory.
#[cfg(target_os = "linux")]
#[test]
fn a_search_path_ld_script_opens_the_object_it_names() {
    let s = twice_packages("script", "twice");
    let native = s.0.join("lib/native");
    if !cc(
        &native,
        &["-shared", "-fPIC", "twice.c", "-o", "libtwice_impl.so"],
    ) {
        return;
    }
    std::fs::write(
        native.join("libtwice.so"),
        "/* GNU ld script\n   the object is libtwice_impl.so */\nINPUT ( libtwice_impl.so AS_NEEDED ( libnone_kara.so.9 ) )\n",
    )
    .unwrap();
    let out = karac(&s.0.join("app"), &["run", "--interp"]);
    assert_eq!(text(&out.stdout), "42\n", "{}", text(&out.stderr));
}

/// Only the versioned runtime name is present, as on a system without the
/// library's development package (`libsqlite3.so.0`).
#[cfg(target_os = "linux")]
#[test]
fn a_library_with_only_its_versioned_name_opens() {
    let s = twice_packages("versioned", "twice");
    let native = s.0.join("lib/native");
    if !cc(
        &native,
        &[
            "-shared",
            "-fPIC",
            "-Wl,-soname,libtwice.so.0",
            "twice.c",
            "-o",
            "libtwice.so.0",
        ],
    ) {
        return;
    }
    let out = karac(&s.0.join("app"), &["run", "--interp"]);
    assert_eq!(text(&out.stdout), "42\n", "{}", text(&out.stderr));
}

/// A library that opens nowhere names every file it tried and why, so the
/// first reason (the one that usually matters) is not hidden by the last.
#[cfg(unix)]
#[test]
fn a_library_that_opens_nowhere_reports_every_attempt() {
    let s = libm_packages("missing", "libs = [\"nosuch_kara_lib\"]\n");
    let out = karac(&s.0.join("app"), &["run", "--interp"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("cannot load the library `nosuch_kara_lib` that the dependency `lib`'s [link] table names"),
        "{err}"
    );
    #[cfg(target_os = "macos")]
    assert!(err.contains("libnosuch_kara_lib.dylib"), "{err}");
    #[cfg(not(target_os = "macos"))]
    {
        assert!(err.contains("libnosuch_kara_lib.so:"), "{err}");
        assert!(err.contains("libnosuch_kara_lib.so.1:"), "{err}");
    }
}
