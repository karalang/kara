//! The compiler gaps the litesql app (kara-katas apps/lib/litesql) found
//! while `karac fix` mended its Rust-shaped draft, one pin each, through the
//! `karac` binary as the Mend loop drives it: `karac fix`, then `karac check`,
//! then the program on the MIR interpreter.
//!
//! - Rust's FFI spellings get fixes: `CString::new(s)` is `s.to_cstring()`,
//!   `&mut x` handed to a `*mut T` parameter is `ptr.mut(x)`, and a `*mut u8`
//!   handed to `CStr.from_ptr` takes ` as *const u8`.
//! - `Some(s)` built from a variant's `String` payload into an
//!   `Option[Str]` result is a view, not a copy refused as E0313.
//! - `T.from("lit")` picks `impl From[Str]`, on the check and at run time.
//! - A module fixed alone while another file of its package does not parse
//!   keeps its package's `public_effects` and its match arms.
//! - A test companion's import is no cycle edge (design.md § Colocated
//!   tests), while a cycle between two modules is still E0223.
//! - A test companion reads its sibling's imports, an alias that reuses an
//!   outer name (`Result[T]`) among them.
//!
//! And the whole: the Rust-shaped draft (`tests/fixtures/litesql/draft`),
//! mended by `karac fix` alone, is the library and program that
//! `tests/mir_litesql_package.rs` runs.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str, files: &[(&str, &str)]) -> Scratch {
        let d =
            std::env::temp_dir().join(format!("karac-litesql-rows-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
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

fn runs(dir: &Path, file: &str) -> String {
    let out = karac(dir, &["run", "--interp", file]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout)
}

/// `main.kara` mended by `karac fix`: its fixed text, which checks clean.
fn mended(tag: &str, src: &str) -> (Scratch, String) {
    let s = Scratch::new(tag, &[("main.kara", src)]);
    let out = karac(&s.0, &["fix", "main.kara"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let fixed = s.read("main.kara");
    checks_clean(&s.0, &["main.kara"]);
    (s, fixed)
}

#[test]
fn rust_cstring_new_mends_to_to_cstring() {
    let (s, fixed) = mended(
        "cstring",
        "fn main() {\n    let s = \"hi\";\n    let c = CString.new(s).unwrap();\n    println(f\"{c.as_bytes().len()}\");\n}\n",
    );
    assert!(
        fixed.contains("let c = s.to_cstring().unwrap();"),
        "{fixed}"
    );
    assert_eq!(runs(&s.0, "main.kara"), "2\n");
}

#[test]
fn rust_out_pointer_borrow_mends_to_ptr_mut() {
    let (s, fixed) = mended(
        "outptr",
        "fn set(p: *mut i64) {\n    // Safety: `p` points at a live i64.\n    unsafe { *p = 3; }\n}\nfn main() {\n    let mut x: i64 = 0;\n    set(&mut x);\n    println(f\"{x}\");\n}\n",
    );
    assert!(fixed.contains("set(ptr.mut(x));"), "{fixed}");
    assert_eq!(runs(&s.0, "main.kara"), "3\n");
}

#[test]
fn cstr_from_ptr_of_a_mut_pointer_mends_with_a_const_cast() {
    let (s, fixed) = mended(
        "fromptr",
        "fn show(p: *mut u8) -> String {\n    // Safety: `p` is a NUL-terminated string that outlives the call.\n    let s = unsafe { CStr.from_ptr(p) };\n    s.to_string_lossy().to_string()\n}\nfn main() {\n    let c = \"hey\".to_cstring().unwrap();\n    // Safety: `show` only reads through the pointer.\n    println(f\"{show(unsafe { c.as_ptr() as *mut u8 })}\");\n}\n",
    );
    assert!(fixed.contains("CStr.from_ptr(p as *const u8)"), "{fixed}");
    assert_eq!(runs(&s.0, "main.kara"), "hey\n");
}

#[test]
fn some_of_a_string_payload_into_an_option_str_result_is_a_view() {
    let s = Scratch::new(
        "someview",
        &[(
            "main.kara",
            "enum Value {\n    Text(String),\n    Int(i64),\n}\nimpl Value {\n    fn as_text(self) -> Option[Str] {\n        match self {\n            Value.Text(s) => Some(s),\n            _ => None,\n        }\n    }\n}\nfn main() {\n    let v = Value.Text(\"abc\".to_string());\n    println(f\"{v.as_text().unwrap_or(\"-\")}\");\n    println(f\"{Value.Int(1).as_text().unwrap_or(\"-\")}\");\n}\n",
        )],
    );
    checks_clean(&s.0, &["main.kara"]);
    assert_eq!(runs(&s.0, "main.kara"), "abc\n-\n");
}

#[test]
fn from_of_a_literal_picks_the_str_impl() {
    let s = Scratch::new(
        "fromstr",
        &[(
            "main.kara",
            "enum Value {\n    Text(String),\n    Int(i64),\n}\nimpl From[i64] for Value {\n    fn from(n: i64) -> Value { Value.Int(n) }\n}\nimpl From[Str] for Value {\n    fn from(s: Str) -> Value { Value.Text(s.to_string()) }\n}\nfn show(v: Value) -> String {\n    match v {\n        Value.Text(s) => f\"text {s}\",\n        Value.Int(n) => f\"int {n}\",\n    }\n}\nfn main() {\n    println(show(Value.from(\"lit\")));\n    println(show(Value.from(7)));\n}\n",
        )],
    );
    checks_clean(&s.0, &["main.kara"]);
    assert_eq!(runs(&s.0, "main.kara"), "text lit\nint 7\n");
}

const LONE_SHOW: &str = "import kind.Kind;

pub fn show(k: Kind) -> String {
    match k {
        Kind.Small => {
            println(\"small\");
            \"s\".to_string()
        }
        Kind.Large(n) => f\"large {n}\",
    }
}
";

#[test]
fn a_module_fixed_while_a_sibling_does_not_parse_keeps_its_package_view() {
    let s = Scratch::new(
        "lone",
        &[
            (
                "kara.toml",
                "[package]\nname = \"lf\"\nversion = \"0.1.0\"\npublic_effects = \"inferred\"\n",
            ),
            (
                "src/kind.kara",
                "pub enum Kind {\n    Small,\n    Large(i64),\n}\n",
            ),
            ("src/show.kara", LONE_SHOW),
            (
                "src/broken.kara",
                "use std::fmt;\n\npub fn twice(n: i64) -> i64 {\n    n * 2\n}\n",
            ),
            (
                "src/lib.kara",
                "pub import kind.Kind;\npub import show.show;\npub import broken.twice;\n",
            ),
        ],
    );
    let out = karac(&s.0, &["fix", "src/show.kara"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    // No `with` clause under "inferred", and both arms kept.
    assert_eq!(s.read("src/show.kara"), LONE_SHOW);
}

const CONN: &str = "import stmt.Stmt;

pub struct Conn {
    pub name: String,
}

impl Conn {
    pub fn prepare(self, sql: Str) -> Stmt {
        Stmt { sql: f\"{self.name}: {sql}\" }
    }
}
";

fn conn_stmt(tag: &str, stmt: &str) -> Scratch {
    Scratch::new(
        tag,
        &[
            ("kara.toml", "[package]\nname = \"tc\"\nversion = \"0.1.0\"\n"),
            ("src/conn.kara", CONN),
            ("src/stmt.kara", stmt),
            (
                "src/stmt_test.kara",
                "import conn.Conn;\n\ntest \"a statement is prepared on a connection\" {\n    let c = Conn { name: \"main\".to_string() };\n    assert_eq(c.prepare(\"select 1\").sql, \"main: select 1\");\n}\n",
            ),
            ("src/lib.kara", "pub import conn.Conn;\npub import stmt.Stmt;\n"),
        ],
    )
}

#[test]
fn a_test_companion_import_is_no_cycle_edge() {
    let s = conn_stmt("companion", "pub struct Stmt {\n    pub sql: String,\n}\n");
    checks_clean(&s.0, &[]);
    let out = karac(&s.0, &["test", "--interp"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("\"type\":\"summary\",\"total\":1,\"passed\":1,\"failed\":0"),
        "{stdout}\n{}",
        text(&out.stderr)
    );
}

#[test]
fn an_import_cycle_between_two_modules_is_still_e0223() {
    let s = conn_stmt(
        "cycle",
        "import conn.Conn;\n\npub struct Stmt {\n    pub sql: String,\n}\n\npub fn owner(c: Conn) -> String {\n    c.name.clone()\n}\n",
    );
    let out = karac(&s.0, &["check"]);
    let err = text(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("E0223"), "{err}");
}

#[test]
fn a_test_companion_reads_its_siblings_alias_import() {
    let s = Scratch::new(
        "alias",
        &[
            ("kara.toml", "[package]\nname = \"p\"\nversion = \"0.1.0\"\n"),
            (
                "src/error.kara",
                "pub struct DbError {\n    pub code: i64,\n}\n\npub type Result[T] = Result[T, DbError];\n",
            ),
            ("src/lib.kara", "pub import store.find;\n"),
            (
                "src/store.kara",
                "import error.{DbError, Result};\n\npub fn find(k: i64) -> Result[i64] {\n    if k > 0 {\n        Ok(k)\n    } else {\n        Err(DbError { code: k })\n    }\n}\n",
            ),
            (
                "src/store_test.kara",
                "test \"alias in a test\" {\n    let r: Result[i64] = find(-2);\n    assert_eq(r.err().unwrap().code, -2);\n}\n",
            ),
        ],
    );
    let out = karac(&s.0, &["test", "--interp"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("\"type\":\"summary\",\"total\":1,\"passed\":1,\"failed\":0"),
        "{stdout}\n{}",
        text(&out.stderr)
    );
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
fn the_litesql_draft_mends_to_the_pinned_packages_by_karac_fix_alone() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/litesql");
    let draft = fixtures.join("draft");
    let s = Scratch::new("draft", &[]);
    for rel in files_under(&draft) {
        let to = s.0.join(&rel);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(draft.join(&rel), to).unwrap();
    }
    // A fix can expose the next one, as the Mend loop runs it.
    for _ in 0..4 {
        for pkg in ["litesql", "litesql_demo"] {
            karac(&s.0.join(pkg), &["fix"]);
        }
    }
    for pkg in ["litesql", "litesql_demo"] {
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
    }
}
