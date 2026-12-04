//! Package visibility rows from the probe's gen14 packages:
//!
//! - B-2026-12-04-1: a dependency's entry file is in its own `src/`
//!   (design.md § Visibility), so its `lib.kara` may import a `private` item
//!   of `src/algo.kara`, and the reverse, as it may in its own check. A
//!   dependency's module paths carry the package segment, which put the
//!   entry one directory above its siblings.
//! - B-2026-12-04-2: a re-export never widens visibility (design.md
//!   § Imports, Re-exports). A `pub import` of an item that is not `pub`
//!   warns `reexport_narrower_than_pub` (W0328) in its own package, and a
//!   dependent's import of it is E0111 naming the re-export and the item's
//!   definition.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str, files: &[(&str, &str)]) -> Scratch {
        let d = std::env::temp_dir().join(format!("karac-pkg-vis-{tag}-{}", std::process::id()));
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
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

const LIB_TOML: &str = "[package]\nname = \"lib\"\nversion = \"0.1.0\"\n";
const APP_TOML: &str =
    "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nlib = { path = \"../lib\" }\n";
const APP_GET: &str = "import lib;\n\nfn main() {\n    println(f\"{lib.get()}\");\n}\n";

#[test]
fn a_dependency_entry_imports_a_private_item_of_its_src_dir() {
    let s = Scratch::new(
        "entry-imports",
        &[
            ("lib/kara.toml", LIB_TOML),
            ("lib/src/algo.kara", "private fn helper() -> i64 { 7 }\n"),
            (
                "lib/src/lib.kara",
                "import algo.helper;\n\npub fn get() -> i64 { helper() }\n",
            ),
            ("app/kara.toml", APP_TOML),
            ("app/src/main.kara", APP_GET),
        ],
    );
    let own = karac(&s.0.join("lib"), &["check"]);
    assert!(own.status.success(), "{}", text(&own.stderr));
    let app = s.0.join("app");
    let check = karac(&app, &["check"]);
    assert!(check.status.success(), "{}", text(&check.stderr));
    let run = karac(&app, &["run", "--interp"]);
    assert_eq!(text(&run.stdout), "7\n", "{}", text(&run.stderr));
}

#[test]
fn a_dependency_module_imports_a_private_item_of_its_entry() {
    let s = Scratch::new(
        "module-imports-entry",
        &[
            ("lib/kara.toml", LIB_TOML),
            (
                "lib/src/lib.kara",
                "private fn base() -> i64 { 21 }\n\npub fn get() -> i64 { base() }\n",
            ),
            (
                "lib/src/algo.kara",
                "import base;\n\nfn twice() -> i64 { 2 * base() }\n",
            ),
            ("app/kara.toml", APP_TOML),
            ("app/src/main.kara", APP_GET),
        ],
    );
    let own = karac(&s.0.join("lib"), &["check"]);
    assert!(own.status.success(), "{}", text(&own.stderr));
    let app = s.0.join("app");
    let check = karac(&app, &["check"]);
    assert!(check.status.success(), "{}", text(&check.stderr));
    let run = karac(&app, &["run", "--interp"]);
    assert_eq!(text(&run.stdout), "21\n", "{}", text(&run.stderr));
}

/// The control: a `private` item stays out of reach of another directory,
/// in the package's own check and as a dependency.
#[test]
fn a_private_item_out_of_its_directory_is_still_e0111() {
    let s = Scratch::new(
        "control",
        &[
            ("lib/kara.toml", LIB_TOML),
            ("lib/src/algo.kara", "private fn helper() -> i64 { 7 }\n"),
            (
                "lib/src/inner/a.kara",
                "import algo.helper;\n\nfn g() -> i64 { helper() }\n",
            ),
            ("lib/src/lib.kara", "pub fn get() -> i64 { 1 }\n"),
            ("app/kara.toml", APP_TOML),
            ("app/src/main.kara", APP_GET),
        ],
    );
    for dir in ["lib", "app"] {
        let out = karac(&s.0.join(dir), &["check"]);
        let err = text(&out.stderr);
        assert!(!out.status.success(), "{dir}: {err}");
        assert!(
            err.contains("E0111") && err.contains("`helper`"),
            "{dir}: {err}"
        );
    }
}

fn reexport(tag: &str, vis: &str) -> Scratch {
    Scratch::new(
        tag,
        &[
            ("lib/kara.toml", LIB_TOML),
            (
                "lib/src/algo/sort.kara",
                &format!("{vis}fn fn7() -> i64 {{ 58 }}\n"),
            ),
            (
                "lib/src/lib.kara",
                "pub import algo.sort.fn7 as re_fn7;\n\npub fn get() -> i64 { re_fn7() }\n",
            ),
            ("app/kara.toml", APP_TOML),
            (
                "app/src/main.kara",
                "import lib.re_fn7;\n\nfn main() {\n    println(f\"{re_fn7()}\");\n}\n",
            ),
        ],
    )
}

#[test]
fn a_pub_import_of_a_default_item_warns_w0328() {
    let s = reexport("w0328", "");
    let lib = s.0.join("lib");
    let out = karac(&lib, &["check"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains("warning[reexport_narrower_than_pub]: src/lib.kara:1:"),
        "{err}"
    );
    assert!(
        err.contains("`algo.sort.fn7`") && err.contains("default (package-internal)"),
        "{err}"
    );
    let json = karac(&lib, &["check", "--output=json"]);
    let doc = text(&json.stdout);
    assert!(doc.contains("\"code\":\"W0328\""), "{doc}");
    let allowed = karac(&lib, &["check", "-A", "reexport_narrower_than_pub"]);
    assert!(
        !text(&allowed.stderr).contains("reexport_narrower_than_pub"),
        "{}",
        text(&allowed.stderr)
    );
}

#[test]
fn a_denied_w0328_is_e0328_and_fails_the_check() {
    let s = reexport("e0328", "");
    let lib = s.0.join("lib");
    let out = karac(&lib, &["check", "-D", "reexport_narrower_than_pub"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("error[reexport_narrower_than_pub]: src/lib.kara:1:"),
        "{err}"
    );
    let json = karac(
        &lib,
        &["check", "--output=json", "-D", "reexport_narrower_than_pub"],
    );
    let doc = text(&json.stdout);
    assert!(doc.contains("\"code\":\"E0328\""), "{doc}");
}

#[test]
fn a_pub_import_of_a_private_item_in_its_directory_warns_w0328() {
    let s = Scratch::new(
        "w0328-private",
        &[
            ("lib/kara.toml", LIB_TOML),
            ("lib/src/algo.kara", "private fn helper() -> i64 { 7 }\n"),
            (
                "lib/src/lib.kara",
                "pub import algo.helper;\n\npub fn get() -> i64 { helper() }\n",
            ),
        ],
    );
    let out = karac(&s.0.join("lib"), &["check"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains("reexport_narrower_than_pub") && err.contains("`private`"),
        "{err}"
    );
}

#[test]
fn a_pub_import_of_a_pub_item_is_silent() {
    let s = reexport("pub-item", "pub ");
    let out = karac(&s.0.join("lib"), &["check"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        !text(&out.stderr).contains("reexport_narrower_than_pub"),
        "{}",
        text(&out.stderr)
    );
    let run = karac(&s.0.join("app"), &["run", "--interp"]);
    assert_eq!(text(&run.stdout), "58\n", "{}", text(&run.stderr));
}

#[test]
fn a_dependents_import_of_a_narrow_reexport_names_both() {
    let s = reexport("e0111", "");
    let out = karac(&s.0.join("app"), &["check"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("error[E0111]"), "{err}");
    assert!(
        err.contains("`lib.re_fn7` re-exports `fn7` from `lib.algo.sort`"),
        "{err}"
    );
    assert!(err.contains("algo/sort.kara"), "{err}");
    assert!(err.contains("lib/src/lib.kara"), "{err}");
    // The dependency's own W0328 is its own: not repeated to the dependent.
    assert!(!err.contains("reexport_narrower_than_pub"), "{err}");
}
