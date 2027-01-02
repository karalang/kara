//! Rust's `std::path` spellings over a path held as text, which `karac
//! fix` mends to Kāra's path API (library/path.md: a path is its text, and
//! `std.path` holds the functions), B-2026-12-03-26. Through the `karac`
//! binary as the Mend loop drives it: `karac fix`, `karac check`, then the
//! program on the MIR interpreter.
//!
//! - `Path` / `PathBuf` leave the `std.path` import, and their uses become
//!   `Str` / `String`: `&Path` parameters, `Path::new(p)`, `PathBuf::from`.
//! - `p.join(x)` on a path-valued `String` is `path.join(p, x)`, not
//!   Python's `sep.join(items)`; `file_name`, `extension`, `parent`,
//!   `file_stem`, `display` and `to_str` the same way.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str, files: &[(&str, &str)]) -> Scratch {
        let d = std::env::temp_dir().join(format!("karac-path-rows-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for (path, text) in files {
            let p = d.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        Scratch(d)
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.0.join(path)).unwrap()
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

/// `karac check` exits 0 and prints no error.
fn checks_clean(dir: &Path, args: &[&str]) {
    let out = karac(dir, &[&["check"], args].concat());
    let err = text(&out.stderr);
    assert!(
        out.status.success() && !err.lines().any(|l| l.starts_with("error")),
        "{err}"
    );
}

fn runs(dir: &Path) -> String {
    let out = karac(dir, &["run", "--interp", "main.kara"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout)
}

/// `main.kara` mended by `karac fix` (three rounds, as the Mend loop runs
/// it): its fixed text, which checks clean.
fn mended(tag: &str, src: &str) -> (Scratch, String) {
    let s = Scratch::new(tag, &[("main.kara", src)]);
    for _ in 0..3 {
        karac(&s.0, &["fix", "main.kara"]);
    }
    let fixed = s.read("main.kara");
    checks_clean(&s.0, &["main.kara"]);
    (s, fixed)
}

fn has(fixed: &str, parts: &[&str]) {
    for p in parts {
        assert!(fixed.contains(p), "missing {p:?} in:\n{fixed}");
    }
}

#[test]
fn rust_path_types_and_methods_mend_to_the_text_api() {
    let (s, fixed) = mended(
        "types",
        "use std::env;\nuse std::path::{Path, PathBuf};\n\nfn count(dir: &Path) -> usize {\n    dir.to_str().unwrap().len()\n}\n\nfn main() {\n    let base: PathBuf = env::temp_dir();\n    let p = base.join(\"x\").join(\"y.txt\");\n    println!(\"{}\", count(&p) > 0);\n    println!(\"{:?}\", p.file_name());\n    println!(\"{:?}\", p.extension());\n    println!(\"{:?}\", p.file_stem());\n    println!(\"{}\", p.parent().is_some());\n    let q = Path::new(\"a/b.c\");\n    println!(\"{}\", q.display());\n    let r = PathBuf::from(\"c\").join(\"d\");\n    println!(\"{}\", r.display());\n}\n",
    );
    has(
        &fixed,
        &[
            "import std.path;",
            "fn count(dir: Str)",
            "let base: String = env.temp_dir();",
            "path.join(path.join(base, \"x\"), \"y.txt\")",
            "path.file_name(p)",
            "path.stem(p)",
            "let q = \"a/b.c\";",
            "path.join(String.from(\"c\"), \"d\")",
        ],
    );
    assert!(!fixed.contains("Path"), "{fixed}");
    assert_eq!(
        runs(&s.0),
        "true\nSome(\"y.txt\")\nSome(\"txt\")\nSome(\"y\")\ntrue\na/b.c\nc/d\n"
    );
}

#[test]
fn a_join_on_a_text_path_is_the_path_join_without_a_path_import() {
    let (s, fixed) = mended(
        "join",
        "use std::env;\n\nfn main() {\n    let p = env::temp_dir().join(\"karac-x\");\n    println!(\"{}\", p.display().to_string().ends_with(\"/karac-x\"));\n}\n",
    );
    has(
        &fixed,
        &["import std.path;", "path.join(env.temp_dir(), \"karac-x\")"],
    );
    assert_eq!(runs(&s.0), "true\n");
}

#[test]
fn a_python_join_over_a_list_stays_the_list_join() {
    let (s, fixed) = mended(
        "pyjoin",
        "fn main() {\n    let words = [\"a\", \"b\"];\n    println(\", \".join(words));\n}\n",
    );
    has(&fixed, &["words.join(\", \")"]);
    assert_eq!(runs(&s.0), "a, b\n");
}

#[test]
fn the_other_names_of_a_std_path_import_stay() {
    let (s, fixed) = mended(
        "kept",
        "import std.path.{Path, extension};\n\nfn ext(p: ref Path) -> Str {\n    extension(p) ?? \"\"\n}\n\nfn main() {\n    println(ext(\"a/b.tar.gz\"));\n}\n",
    );
    has(
        &fixed,
        &["import std.path.{extension};", "fn ext(p: Str) -> Str"],
    );
    assert_eq!(runs(&s.0), "gz\n");
}

/// B-2026-12-30-6: a same-named binder at any position of a tuple
/// pattern shadows the `PathBuf` name — the separator it holds must
/// not be rewritten to `path.join(base, text)` (`,/ab` for `a,b`).
/// The type migration still lands; the join then refuses help-only.
#[test]
fn a_tuple_binder_shadowing_a_path_name_refuses_the_join() {
    for (tag, shadow) in [
        (
            "tuple-second",
            "    let (_, base) = (0, \",\".to_string());\n    println!(\"{}\", base.join(\"ab\".to_string()));\n",
        ),
        (
            "for-tuple-second",
            "    for (_, base) in [(0, \",\".to_string())] {\n        println!(\"{}\", base.join(\"ab\".to_string()));\n    }\n",
        ),
        (
            "constructor-tuple-second",
            "    if let Some((_, base)) = Some((0, \",\".to_string())) {\n        println!(\"{}\", base.join(\"ab\".to_string()));\n    }\n",
        ),
        (
            "match-tuple-second",
            "    match (0, \",\".to_string()) {\n        (_, base) => println!(\"{}\", base.join(\"ab\".to_string())),\n        _ => {}\n    }\n",
        ),
    ] {
        let src = format!(
            "use std::path::PathBuf;\n\nfn main() {{\n    let base: PathBuf = PathBuf::from(\"a\");\n{shadow}}}\n"
        );
        let s = Scratch::new(tag, &[("main.kara", &src)]);
        for _ in 0..3 {
            karac(&s.0, &["fix", "main.kara"]);
        }
        let fixed = s.read("main.kara");
        assert!(
            fixed.contains("base.join(") && !fixed.contains("path.join(base"),
            "{tag}: separator join rewritten as a path join:\n{fixed}"
        );
        let out = karac(&s.0, &["check", "main.kara"]);
        assert!(!out.status.success(), "{tag}: check unexpectedly clean");
        let err = text(&out.stderr);
        assert!(
            err.lines()
                .any(|l| l.starts_with("error[E0236]:") && l.contains("collect the")),
            "{tag}: missing sep.join refusal:\n{err}\n{fixed}"
        );
    }
}
