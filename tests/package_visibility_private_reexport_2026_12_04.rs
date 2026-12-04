//! B-2026-12-04-45, the remainder of B-2026-12-04-2: a dependent's import of
//! a re-export of a `private` item is E0111 naming the re-export it
//! imported, the item's definition and both files, as the default-visibility
//! case does (tests/package_visibility_rows_2026_12_04.rs). Its help says to
//! make the item `pub`: a file of another package can never move into the
//! item's directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str, files: &[(&str, &str)]) -> Scratch {
        let d = std::env::temp_dir().join(format!(
            "karac-pkg-private-reexport-{tag}-{}",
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

fn check(dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .env("KARAC_THREADS", "1")
        .arg("check")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

const LIB_TOML: &str = "[package]\nname = \"lib\"\nversion = \"0.1.0\"\n";
const APP_TOML: &str =
    "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nlib = { path = \"../lib\" }\n";

/// gen14 seed 348's shape: `lib/src/algo.kara` holds the private item and
/// `lib/src/lib.kara` re-exports it.
fn package(tag: &str, app_main: &str) -> Scratch {
    Scratch::new(
        tag,
        &[
            ("lib/kara.toml", LIB_TOML),
            ("lib/src/algo.kara", "private fn fn5() -> i64 { 13 }\n"),
            (
                "lib/src/lib.kara",
                "pub import algo.fn5 as re_fn5;\n\npub fn get() -> i64 { re_fn5() }\n",
            ),
            ("app/kara.toml", APP_TOML),
            ("app/src/main.kara", app_main),
        ],
    )
}

#[test]
fn a_dependents_import_of_a_private_reexport_names_both() {
    let s = package(
        "reexport",
        "import lib.re_fn5;\n\nfn main() {\n    println(f\"{re_fn5()}\");\n}\n",
    );
    let out = check(&s.0.join("app"));
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("error[E0111]"), "{err}");
    assert!(
        err.contains("`lib.re_fn5` re-exports `fn5` from `lib.algo`"),
        "{err}"
    );
    assert!(err.contains("`private` in package `lib`"), "{err}");
    assert!(err.contains("lib/src/algo.kara"), "{err}");
    assert!(err.contains("lib/src/lib.kara"), "{err}");
    assert!(
        err.contains("mark `fn5` as `pub` in package `lib`"),
        "{err}"
    );
    assert!(!err.contains("move the caller"), "{err}");
}

/// Imported directly, the private item keeps its message, and the help
/// names the package rather than a directory the caller cannot move into.
#[test]
fn a_dependents_direct_import_of_a_private_item_says_make_it_pub() {
    let s = package(
        "direct",
        "import lib.algo.fn5;\n\nfn main() {\n    println(f\"{fn5()}\");\n}\n",
    );
    let out = check(&s.0.join("app"));
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("error[E0111]"), "{err}");
    assert!(
        err.contains("`fn5` in module `lib.algo` is `private`"),
        "{err}"
    );
    assert!(
        err.contains("mark `fn5` as `pub` in package `lib`"),
        "{err}"
    );
    assert!(!err.contains("move the caller"), "{err}");
}
