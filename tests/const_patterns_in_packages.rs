//! Constant patterns (design.md § Constant patterns, review ruling
//! 2026-12-02, example:litesql): a path to a module-level integer or `char`
//! const is an equality pattern, by its own name, imported by name, or by
//! its module's path, and exhaustiveness reads it as the literal it names.
//! A package's per-module passes refused all three with CN-2's E0127, read
//! as bindings. A Const-class name that names no constant is refused with
//! E0263 naming the pattern, and the arms after it are not called
//! unreachable on its account.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn package(tag: &str, files: &[(&str, &str)]) -> Scratch {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "karac-const-pat-{}-{tag}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("kara.toml"),
        format!(
            "[package]\nname = \"{}\"\nversion = \"0.1.0\"\n",
            tag.replace('-', "_")
        ),
    )
    .unwrap();
    for (name, text) in files {
        std::fs::write(dir.join(name), text).unwrap();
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

const FFI: &str =
    "pub const ROW: i32 = 100;\npub const DONE: i32 = 101;\npub const ZERO: u8 = 0;\n";

const MAIN: &str = "import ffi;
import ffi.{DONE, ZERO};

const LOCAL: i32 = 7;

fn name(rc: i32) -> String {
    match rc {
        ffi.ROW => \"row\",
        DONE => \"done\",
        LOCAL => \"local\",
        _ => \"other\",
    }
}

// Both spellings of one constant, and exhaustive with no `_`.
fn low(b: u8) -> i64 {
    match b {
        ffi.ZERO => 0,
        1..=255 => 1,
    }
}

fn low2(b: u8) -> i64 {
    match b {
        ZERO => 0,
        1..=255 => 1,
    }
}

fn main() {
    for rc in [100, 101, 7, 3] {
        println(name(rc));
    }
    println(f\"{low(0)} {low(9)} {low2(0)} {low2(9)}\");
}
";

#[test]
fn a_package_compares_with_its_modules_constants() {
    let p = package("pats", &[("src/ffi.kara", FFI), ("src/main.kara", MAIN)]);
    let check = karac(&p.0, &["check"]);
    assert!(check.status.success(), "{}", text(&check));
    assert!(!text(&check).contains("warning"), "{}", text(&check));
    let out = karac(&p.0, &["run", "--interp"]);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "row\ndone\nlocal\nother\n0 1 0 1\n",
        "{}",
        text(&out)
    );
}

#[test]
fn a_constant_pattern_still_counts_toward_exhaustiveness() {
    let p = package(
        "pats-missing",
        &[
            ("src/ffi.kara", FFI),
            (
                "src/main.kara",
                "import ffi;\nimport ffi.{DONE};\n\nfn name(rc: i32) -> String {\n    match rc {\n        ffi.ROW => \"row\",\n        DONE => \"done\",\n    }\n}\n\nfn main() {\n    println(name(100));\n}\n",
            ),
        ],
    );
    let check = karac(&p.0, &["check"]);
    assert!(!check.status.success());
    assert!(
        text(&check).contains("non-exhaustive match"),
        "{}",
        text(&check)
    );
}

#[test]
fn a_constant_case_name_that_names_no_constant_is_refused_as_the_pattern() {
    let p = package(
        "pats-typo",
        &[
            ("src/ffi.kara", FFI),
            (
                "src/main.kara",
                "import ffi.{DONE};\n\nfn name(rc: i32) -> String {\n    match rc {\n        DONEE => \"done\",\n        _ => \"other\",\n    }\n}\n\nfn main() {\n    println(name(101));\n}\n",
            ),
        ],
    );
    let check = karac(&p.0, &["check"]);
    let t = text(&check);
    assert!(!check.status.success(), "{t}");
    assert!(t.contains("E0263"), "{t}");
    assert!(t.contains("pattern 'DONEE' names no constant"), "{t}");
    assert!(t.contains("did you mean `DONE`?"), "{t}");
    assert!(!t.contains("unreachable"), "{t}");
    assert!(!t.contains("E0127"), "{t}");
}

#[test]
fn a_lone_file_refuses_an_unknown_constant_pattern_the_same_way() {
    let p = package(
        "pats-file",
        &[(
            "src/main.kara",
            "const LOCAL: i32 = 7;\n\nfn main() {\n    let rc = 7;\n    match rc {\n        LOCALL => println(\"l\"),\n        _ => println(\"o\"),\n    }\n}\n",
        )],
    );
    let check = karac(&p.0, &["check", "src/main.kara"]);
    let t = text(&check);
    assert!(t.contains("pattern 'LOCALL' names no constant"), "{t}");
    assert!(t.contains("did you mean `LOCAL`?"), "{t}");
    assert!(!t.contains("unreachable"), "{t}");
}
