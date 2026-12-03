//! The compiler gaps the rv32 app (kara-katas apps/lib/rv32, a RISC-V RV32IM
//! emulator library) found while `karac fix` mended its Rust-shaped draft,
//! one pin each, through the `karac` binary as the Mend loop drives it:
//! `karac fix`, then `karac check`, then the program on the MIR interpreter.
//!
//! - A `//!` module doc in a package no longer loses the library's types
//!   (`Range`) for every module after the first.
//! - Rust's `mod guests;` becomes `import guests;` when the file names
//!   `guests::X`, and is deleted otherwise.
//! - `v[r]` with a bound `Range` is a mutable view where one is needed.
//! - `a & ~1` with `a: u32` is a `u32`.
//! - `unreachable!` and `todo!` with format arguments take an f-string.
//! - Rust's `{:?}` hole is `{x.fmt_debug()}`, Rust's Debug output byte for
//!   byte (design.md § Interpolated strings, review ruling 2026-12-02).
//! - `assert_eq` of a `Slice[u8]` and a list literal compares them as slices.
//! - `matches!(..)` written over several lines mends to a one-line `match`.
//!
//! And the whole: the Rust-shaped draft (`tests/fixtures/rv32/draft`),
//! mended by `karac fix` alone, is the library and program that
//! `tests/mir_rv32_package.rs` runs.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str, files: &[(&str, &str)]) -> Scratch {
        let d = std::env::temp_dir().join(format!("karac-rv32-rows-{tag}-{}", std::process::id()));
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

fn runs(dir: &Path, args: &[&str]) -> String {
    let out = karac(dir, &[&["run", "--interp"], args].concat());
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

const MANIFEST: &str = "[package]\nname = \"pk\"\nversion = \"0.1.0\"\n";

#[test]
fn a_module_doc_in_a_package_keeps_the_library_types() {
    let s = Scratch::new(
        "moddoc",
        &[
            ("kara.toml", MANIFEST),
            ("src/aaa.kara", "pub fn one() -> i64 {\n    1\n}\n"),
            (
                "src/lib.kara",
                "//! A package whose root has a module doc.\n\npub import m.span;\n",
            ),
            (
                "src/m.kara",
                "//! Spans.\n\npub fn span(n: i64) -> Range[i64] {\n    0..n\n}\n",
            ),
        ],
    );
    checks_clean(&s.0, &[]);
    checks_clean(&s.0, &["src/m.kara"]);
}

#[test]
fn rust_mod_line_becomes_an_import_when_its_paths_are_used() {
    let s = Scratch::new(
        "modimport",
        &[
            ("kara.toml", MANIFEST),
            (
                "src/main.kara",
                "mod guests;\nmod quiet;\n\nuse quiet::hush;\n\nfn main() {\n    hush();\n    println!(\"{}\", guests::N);\n}\n",
            ),
            ("src/guests.kara", "pub const N: i64 = 7;\n"),
            ("src/quiet.kara", "pub fn hush() {}\n"),
        ],
    );
    for _ in 0..3 {
        karac(&s.0, &["fix"]);
    }
    let fixed = s.read("src/main.kara");
    assert!(fixed.starts_with("import guests;\n"), "{fixed}");
    assert!(!fixed.contains("import quiet;"), "{fixed}");
    checks_clean(&s.0, &[]);
    assert_eq!(runs(&s.0, &[]), "7\n");
}

#[test]
fn a_bound_range_index_is_a_mutable_view() {
    let s = Scratch::new(
        "rangeview",
        &[(
            "main.kara",
            "struct M {\n    bytes: Vec[u8],\n}\n\nimpl M {\n    fn span(self, a: i64) -> Result[Range[i64], String] {\n        Ok(a..a + 2)\n    }\n\n    fn put(mut ref self, a: i64) -> Result[(), String] {\n        let r = self.span(a)?;\n        for (i, x) in self.bytes[r].iter_mut().enumerate() {\n            *x = (i + 10) as u8;\n        }\n        Ok(())\n    }\n\n    fn fill(mut ref self, r: Range[i64], d: Slice[u8]) {\n        self.bytes[r].clone_from_slice(d);\n    }\n}\n\nfn main() {\n    let mut m = M { bytes: Vec.filled(6, 0u8) };\n    m.put(0).unwrap();\n    m.fill(3..5, [7u8, 8u8].as_slice());\n    let mut v = Vec.filled(4, 0u8);\n    let r = 1..3;\n    v[r].clone_from_slice([5u8, 6u8].as_slice());\n    for b in m.bytes.iter() {\n        print(f\"{b} \");\n    }\n    for b in v.iter() {\n        print(f\"{b} \");\n    }\n    println(\"\");\n}\n",
        )],
    );
    checks_clean(&s.0, &["main.kara"]);
    assert_eq!(runs(&s.0, &["main.kara"]), "10 11 0 7 8 0 0 5 6 0 \n");
}

#[test]
fn a_complemented_literal_takes_its_peer_operand_type() {
    let s = Scratch::new(
        "complement",
        &[(
            "main.kara",
            "fn main() {\n    let a: u32 = 7;\n    let c: u8 = 0xf0;\n    let t1: u32 = a & ~1;\n    let t3 = a & ~1;\n    let t6 = c | ~0xf0;\n    let t8: u32 = ~0;\n    let mut x = a;\n    x = t3;\n    let mut z = c;\n    z = t6;\n    println(f\"{t1} {x} {z} {t8} {~5}\");\n}\n",
        )],
    );
    checks_clean(&s.0, &["main.kara"]);
    assert_eq!(runs(&s.0, &["main.kara"]), "6 6 255 4294967295 -6\n");
}

#[test]
fn unreachable_and_todo_with_format_arguments_take_an_f_string() {
    let (s, fixed) = mended(
        "unreachable",
        "fn f(n: i64) -> i64 {\n    match n {\n        0 => 1,\n        _ => unreachable!(\"{} is not zero\", n),\n    }\n}\n\nfn g(n: i64) -> i64 {\n    if n > 0 {\n        return n;\n    }\n    todo!(\"negative {}\", n)\n}\n\nfn main() {\n    println(f\"{f(0)} {g(2)}\");\n}\n",
    );
    assert!(
        fixed.contains("unreachable(f\"{n} is not zero\")"),
        "{fixed}"
    );
    assert!(fixed.contains("todo(f\"negative {n}\")"), "{fixed}");
    assert_eq!(runs(&s.0, &["main.kara"]), "1 2\n");
}

/// The values a Rust program prints with `{:?}`, and what `rustc` 1.97
/// prints for them: `fmt_debug` must agree byte for byte.
#[test]
fn rust_debug_hole_mends_to_fmt_debug_with_rusts_output() {
    let (s, fixed) = mended(
        "debughole",
        "#[derive(Debug, Clone, Copy, PartialEq)]\nenum Op {\n    Add,\n    Lui,\n}\n\n#[derive(Debug)]\nstruct P {\n    x: i64,\n    name: String,\n    tag: Option<u8>,\n}\n\n#[derive(Debug)]\nenum Shape {\n    Dot(i32),\n    Box { w: u32, h: u32 },\n}\n\nfn main() {\n    let s = String::from(\"hi \\\"there\\\"\");\n    let o: Option<i64> = Some(3);\n    let n: Option<String> = None;\n    let v = vec![1, 2, 3];\n    let vs = vec![\"a\".to_string(), \"b\".to_string()];\n    let p = P { x: -4, name: \"q\".to_string(), tag: Some(7) };\n    let op = Op::Lui;\n    println!(\"{:?} {:?} {:?}\", s, o, n);\n    println!(\"{:?} {:?}\", v, vs);\n    println!(\"{:?}\", p);\n    println!(\"{op:?} {:?}\", Op::Add);\n    println!(\"{:?} {:?}\", Shape::Dot(-1), Shape::Box { w: 2, h: 3 });\n    println!(\"{:?} {:?}\", 'c', 1.5f64);\n    println!(\"{:?}\", (1, \"x\"));\n    let r: Result<i64, String> = Err(\"bad\".to_string());\n    println!(\"{:?}\", r);\n    println!(\"{:?}\", v.len() + 1);\n}\n",
    );
    assert!(fixed.contains("{s.fmt_debug()}"), "{fixed}");
    assert!(fixed.contains("{op.fmt_debug()}"), "{fixed}");
    assert!(fixed.contains("{(v.len() + 1).fmt_debug()}"), "{fixed}");
    assert_eq!(
        runs(&s.0, &["main.kara"]),
        "\"hi \\\"there\\\"\" Some(3) None\n[1, 2, 3] [\"a\", \"b\"]\nP { x: -4, name: \"q\", tag: Some(7) }\nLui Add\nDot(-1) Box { w: 2, h: 3 }\n'c' 1.5\n(1, \"x\")\nErr(\"bad\")\n4\n"
    );
}

#[test]
fn rust_pretty_debug_hole_has_no_fix() {
    let s = Scratch::new(
        "prettydebug",
        &[(
            "main.kara",
            "fn main() {\n    let v = vec![1, 2];\n    println!(\"{:#?}\", v);\n}\n",
        )],
    );
    let out = karac(&s.0, &["check", "main.kara"]);
    assert!(
        text(&out.stderr).contains("pretty-printed Debug form"),
        "{}",
        text(&out.stderr)
    );
    karac(&s.0, &["fix", "main.kara"]);
    assert!(s.read("main.kara").contains("println!(\"{:#?}\", v);"));
}

#[test]
fn assert_eq_of_a_slice_and_a_list_compares_them_as_slices() {
    let s = Scratch::new(
        "assertslice",
        &[(
            "main.kara",
            "fn middle(v: Vec[u8]) -> Slice[u8] {\n    v[1..3]\n}\n\nfn main() {\n    let v: Vec[u8] = [1, 2, 3, 4];\n    let s = middle(v);\n    assert_eq(s, [2, 3]);\n    let w: Vec[u8] = [104, 105];\n    assert_eq(w, b\"hi\");\n    println(\"ok\");\n    assert_eq(s, [2, 4]);\n}\n",
        )],
    );
    checks_clean(&s.0, &["main.kara"]);
    let out = karac(&s.0, &["run", "--interp", "main.kara"]);
    assert_eq!(text(&out.stdout), "ok\n");
    let err = text(&out.stderr);
    assert!(
        err.contains("left:  [2, 3]") && err.contains("right: [2, 4]"),
        "{err}"
    );
}

#[test]
fn a_matches_call_over_several_lines_mends_to_a_one_line_match() {
    let (s, fixed) = mended(
        "matchesml",
        "#[derive(Clone, Copy, PartialEq)]\nenum Op {\n    A,\n    B,\n    C,\n}\n\nfn wide(op: Op) -> bool {\n    op == Op::A\n        || matches!(\n            op,\n            Op::B | Op::C\n        )\n}\n\nfn main() {\n    println!(\"{} {}\", wide(Op::C), wide(Op::A));\n}\n",
    );
    assert!(
        fixed.contains("or match op { Op.B | Op.C => true, _ => false }"),
        "{fixed}"
    );
    assert_eq!(runs(&s.0, &["main.kara"]), "true true\n");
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
fn the_rv32_draft_mends_to_the_pinned_packages_by_karac_fix_alone() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rv32");
    let draft = fixtures.join("draft");
    let s = Scratch::new("draft", &[]);
    for rel in files_under(&draft) {
        let to = s.0.join(&rel);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(draft.join(&rel), to).unwrap();
    }
    // A fix can expose the next one, as the Mend loop runs it.
    for _ in 0..4 {
        for pkg in ["rv32", "rv32_demo"] {
            karac(&s.0.join(pkg), &["fix"]);
        }
    }
    for pkg in ["rv32", "rv32_demo"] {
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
