//! The compiler gaps the search app (kara-katas apps/lib/search, a
//! ripgrep-shaped search library with globs, ignore files and a directory
//! walk) found while `karac fix` mended its Rust-shaped draft, one pin each,
//! through the `karac` binary as the Mend loop drives it: `karac fix`, then
//! `karac check`, then the program on the MIR interpreter.
//!
//! - A raw format string, `format!(r"\b{}", p)`, mends to an f-string
//!   (B-2026-12-03-18).
//! - `use std::env;` is deleted, as `use std::fs;` is (B-2026-12-03-19).
//! - The `regex` crate is `std.regex`: its import, `Regex::new`,
//!   `regex::escape`, `find_iter` and a `Match`'s `start()`, `end()` and
//!   `as_str()` (B-2026-12-03-20).
//! - Unix's `symlink` and `PermissionsExt`, `meta.file_type().is_symlink()`,
//!   the `read_dir` entry chain and `path.display()` (B-2026-12-03-21).
//! - `s.rsplit(sep).next()` is `s.split(sep).last()` (B-2026-12-03-22).
//! - `split_first` and `split_last` on a slice, a `Vec` and an array
//!   (B-2026-12-03-23).
//! - `s.parse()` into a `Result<usize, _>` keeps its target in step when the
//!   `usize` becomes `i64` (B-2026-12-03-24).
//! - Rust's `const Q: &[&[&str]]` is a static `Slice[Slice[Str]]` constant,
//!   ragged rows and all, which a function may return a view of
//!   (B-2026-12-03-25, design.md § Constants).
//!
//! And the whole: the Rust-shaped draft (`tests/fixtures/search/draft`),
//! mended by `karac fix` alone, is the library and program that
//! `tests/mir_search_package.rs` runs.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str, files: &[(&str, &str)]) -> Scratch {
        let d =
            std::env::temp_dir().join(format!("karac-search-rows-{tag}-{}", std::process::id()));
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
fn a_raw_format_string_mends_to_an_f_string() {
    let (s, fixed) = mended("raw", "fn word(p: &str) -> String {\n    format!(r\"\\b(?:{})\\b\", p)\n}\nfn main() {\n    println!(\"{}\", word(\"a|b\"));\n}\n");
    has(&fixed, &["f\"\\\\b(?:{p})\\\\b\""]);
    assert_eq!(runs(&s.0), "\\b(?:a|b)\\b\n");
}

#[test]
fn rust_use_std_env_is_deleted_and_display_dropped() {
    let (s, fixed) = mended("env", "use std::env;\n\nfn main() {\n    let args: Vec<String> = env::args().collect();\n    let dir = env::temp_dir();\n    println!(\"{} {}\", args.len() > 0, dir.display().to_string().len() > 0);\n}\n");
    has(&fixed, &["env.args()", "dir.to_string()"]);
    assert!(!fixed.contains("use std"), "{fixed}");
    assert!(!fixed.contains("import"), "{fixed}");
    assert!(!fixed.contains("display"), "{fixed}");
    assert_eq!(runs(&s.0), "true true\n");
}

#[test]
fn the_regex_crate_mends_to_std_regex() {
    let (s, fixed) = mended("regex", "use regex::Regex;\n\nfn main() {\n    let re = Regex::new(&format!(\"(?i){}\", regex::escape(\"a.b\"))).unwrap();\n    for m in re.find_iter(\"xA.Bx a.b axb\") {\n        println!(\"{} {} {}\", m.start(), m.end(), m.as_str());\n    }\n}\n");
    has(
        &fixed,
        &[
            "import std.regex.{Regex};",
            "Regex.compile(",
            "Regex.escape(\"a.b\")",
            "re.find_all(",
            "{m.start} {m.end} {m.text}",
        ],
    );
    assert_eq!(runs(&s.0), "1 4 A.B\n6 9 a.b\n");
}

#[test]
fn unix_fs_extensions_and_entry_chains_mend_to_fs() {
    let (s, fixed) = mended("unixfs", "use std::fs;\nuse std::os::unix::fs::{symlink, PermissionsExt};\n\nfn main() {\n    let d = format!(\"{}/karac-search-rows-unixfs\", std::env::temp_dir().display());\n    let _ = fs::remove_dir_all(&d);\n    fs::create_dir_all(&d).unwrap();\n    let f = format!(\"{}/t.sh\", d);\n    fs::write(&f, \"x\").unwrap();\n    fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();\n    symlink(&f, format!(\"{}/link\", d)).unwrap();\n    let meta = fs::symlink_metadata(format!(\"{}/link\", d)).unwrap();\n    println!(\"{}\", meta.file_type().is_symlink());\n    let names: Vec<String> = fs::read_dir(&d).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();\n    println!(\"{:?}\", names);\n    fs::remove_dir_all(&d).unwrap();\n}\n");
    has(
        &fixed,
        &[
            "fs.set_permissions(f, 0o755)",
            "fs.symlink(f, ",
            "meta.is_symlink",
            "fs.read_dir(d).unwrap();",
        ],
    );
    assert!(!fixed.contains("std.os"), "{fixed}");
    assert!(!fixed.contains("PermissionsExt"), "{fixed}");
    assert!(!fixed.contains("file_type"), "{fixed}");
    assert!(!fixed.contains("filter_map"), "{fixed}");
    assert_eq!(runs(&s.0), "true\n[\"link\", \"t.sh\"]\n");
}

#[test]
fn rsplit_next_mends_to_split_last() {
    let (s, fixed) = mended("rsplit", "fn base(p: &str) -> &str {\n    p.rsplit('/').next().unwrap_or(p)\n}\nfn main() {\n    println!(\"{} {}\", base(\"a/b/c.rs\"), base(\"top\"));\n}\n");
    has(&fixed, &["p.split(\"/\").last().unwrap_or(p)"]);
    assert!(!fixed.contains("to_string"), "{fixed}");
    assert_eq!(runs(&s.0), "c.rs top\n");
}

#[test]
fn split_first_and_split_last_view_the_rest() {
    let (s, fixed) = mended("split1", "fn sum(v: &[i64]) -> i64 {\n    match v.split_first() {\n        Some((h, rest)) => h + sum(rest),\n        None => 0,\n    }\n}\nfn main() {\n    let v = vec![1, 2, 3];\n    let a = [4, 5];\n    println!(\"{} {:?}\", sum(&v), a.split_last().map(|(l, r)| (*l, r.len())));\n}\n");
    has(&fixed, &["v.split_first()", "a.split_last()"]);
    assert_eq!(runs(&s.0), "6 Some((5, 1))\n");
}

#[test]
fn a_usize_parse_follows_its_signature_to_i64() {
    let (s, fixed) = mended("parse", "fn number(s: &str) -> Result<usize, String> {\n    s.parse().map_err(|_| format!(\"not a number: {}\", s))\n}\nfn main() {\n    let v = vec![1, 2, 3];\n    let n = number(\"2\").unwrap();\n    println!(\"{} {}\", v.len() > n, number(\"x\").is_err());\n}\n");
    has(&fixed, &["Result[i64, String]", "i64.parse(s)"]);
    assert!(!fixed.contains("usize"), "{fixed}");
    assert_eq!(runs(&s.0), "true true\n");
}

#[test]
fn a_ragged_constant_table_of_slices_is_static_data() {
    let (s, fixed) = mended("constslice", "const QUERIES: &[&[&str]] = &[&[\"-n\", \"fn\"], &[\"-i\"], &[]];\n\nfn longest() -> &'static [&'static str] {\n    let mut best = QUERIES[0];\n    for q in QUERIES {\n        if q.len() > best.len() {\n            best = q;\n        }\n    }\n    best\n}\n\nfn main() {\n    for q in QUERIES.iter() {\n        println!(\"{}\", q.join(\" \"));\n    }\n    println!(\"{}\", longest().len());\n}\n");
    has(
        &fixed,
        &[
            "const QUERIES: Slice[Slice[Str]] = [[\"-n\", \"fn\"], [\"-i\"], []];",
            "fn longest() -> Slice[Str] {",
        ],
    );
    assert!(!fixed.contains("Array"), "{fixed}");
    assert_eq!(runs(&s.0), "-n fn\n-i\n\n2\n");
}

fn files_under(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p.strip_prefix(root).unwrap().to_path_buf());
            }
        }
    }
    out.sort();
    out
}

#[test]
fn the_search_draft_mends_to_the_pinned_packages_by_karac_fix_alone() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/search");
    let draft = fixtures.join("draft");
    let s = Scratch::new("draft", &[]);
    for rel in files_under(&draft) {
        let to = s.0.join(&rel);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(draft.join(&rel), to).unwrap();
    }
    // A fix can expose the next one, as the Mend loop runs it.
    for _ in 0..2 {
        for pkg in ["search", "search_demo"] {
            karac(&s.0.join(pkg), &["fix"]);
        }
    }
    for pkg in ["search", "search_demo"] {
        let (got, want) = (s.0.join(pkg), fixtures.join(pkg));
        assert_eq!(files_under(&got), files_under(&want), "{pkg}");
        for rel in files_under(&want) {
            assert_eq!(
                std::fs::read_to_string(got.join(&rel)).unwrap(),
                std::fs::read_to_string(want.join(&rel)).unwrap(),
                "{pkg}/{}",
                rel.display()
            );
        }
        checks_clean(&got, &[]);
    }
}
