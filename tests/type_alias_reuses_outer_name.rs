//! An alias may reuse an outer name (design.md § Type aliases, review
//! ruling 2026-12-02, example:litesql): inside its own right-hand side the
//! alias's name means what it meant outside, so `type Result[T] =
//! Result[T, DbError]` is a one-parameter `Result` over the prelude's
//! two-parameter one. It was refused as a cycle (`Result` -> `Result`). An
//! alias that names itself with nothing outside of that name still is.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str, files: &[(&str, &str)]) -> Scratch {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "karac-alias-outer-{}-{tag}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (name, text) in files {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    Scratch(dir)
}

fn karac(dir: &Path, args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr)
}

const ONE_FILE: &str = "struct DbError {
    code: i64,
}

type Result[T] = Result[T, DbError];

fn find(k: i64) -> Result[i64] {
    if k > 0 {
        Ok(k * 2)
    } else {
        Err(DbError { code: k })
    }
}

fn twice(k: i64) -> Result[i64] {
    let a = find(k)?;
    Ok(a + find(a)?)
}

fn main() {
    for k in [3, -1] {
        match twice(k) {
            Ok(v) => println(f\"ok {v}\"),
            Err(e) => println(f\"err {e.code}\"),
        }
    }
}
";

#[test]
fn an_alias_named_like_the_prelude_type_it_narrows_runs() {
    let s = scratch("file", &[("main.kara", ONE_FILE)]);
    let check = karac(&s.0, &["check", "main.kara"]);
    assert!(check.status.success(), "{}", text(&check));
    let out = karac(&s.0, &["__mir-run", "main.kara"]);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "ok 18\nerr -1\n",
        "{}",
        text(&out)
    );
}

#[test]
fn a_dependency_s_result_alias_leaves_its_user_s_prelude_result_alone() {
    let s = scratch(
        "pkg",
        &[
            ("al/kara.toml", "[package]\nname = \"al\"\nversion = \"0.1.0\"\n"),
            (
                "al/src/lib.kara",
                "pub import error.{DbError, Result};\npub import store.find;\n",
            ),
            (
                "al/src/error.kara",
                "pub struct DbError {\n    pub code: i64,\n}\n\npub type Result[T] = Result[T, DbError];\n",
            ),
            (
                "al/src/store.kara",
                "import error.{DbError, Result};\n\npub fn find(k: i64) -> Result[i64] {\n    if k > 0 {\n        Ok(k * 2)\n    } else {\n        Err(DbError { code: k })\n    }\n}\n",
            ),
            (
                "app/kara.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nal = { path = \"../al\" }\n",
            ),
            (
                "app/src/main.kara",
                "import al.{find, DbError};\n\nfn twice(k: i64) -> Result[i64, DbError] {\n    let a = find(k)?;\n    Ok(a + find(a)?)\n}\n\nfn main() {\n    for k in [3, -1] {\n        match twice(k) {\n            Ok(v) => println(f\"ok {v}\"),\n            Err(e) => println(f\"err {e.code}\"),\n        }\n    }\n}\n",
            ),
        ],
    );
    let app = s.0.join("app");
    let check = karac(&app, &["check"]);
    assert!(check.status.success(), "{}", text(&check));
    let out = karac(&app, &["run", "--interp"]);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "ok 18\nerr -1\n",
        "{}",
        text(&out)
    );
}

#[test]
fn an_alias_of_its_own_name_with_nothing_outside_is_still_a_cycle() {
    let s = scratch(
        "cycle",
        &[("main.kara", "type Widget[T] = Widget[T];\nfn main() {}\n")],
    );
    let check = karac(&s.0, &["check", "main.kara"]);
    assert!(!check.status.success());
    assert!(
        text(&check).contains("(`Widget` -> `Widget`)"),
        "{}",
        text(&check)
    );
}
