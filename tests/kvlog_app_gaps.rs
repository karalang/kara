//! Gaps the kvlog app (kara-katas apps/lib/kvlog, an embedded key-value
//! store with a write-ahead log) found mending its Rust-shaped draft, a
//! package of modules with its own tests: a `Display` built from several
//! `write!(f, ..)?` calls (B-2026-11-27-90), a package's `mod x;` lines and
//! `crate::` / `{self, ..}` imports (B-2026-11-27-91), Rust's inline test
//! module (B-2026-11-27-92), package fixes lost to renames, missed in test
//! files or needing several runs (B-2026-11-27-93), Rust's `std::io` /
//! `std::fs` spellings (B-2026-11-27-94), `range(a..)` over a `String` key
//! (B-2026-11-27-95), a closure taking a tuple pattern made `OnceFn`
//! (B-2026-11-27-96), a same-type cast and `Metadata.len()`
//! (B-2026-11-27-97), and a byte-string constant at `Slice[u8]`
//! (B-2026-11-27-98).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn karac_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-kvlog-gaps-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `karac fix` on `file` (in `dir`) until it has nothing left to apply, as
/// the Mend loop runs it; then the program's output on the MIR interpreter.
fn mend_and_run(dir: &Path, file: &str) -> String {
    let mut settled = false;
    for _ in 0..6 {
        let out = karac_in(dir, &["fix", file]);
        if text(&out).contains("no fixable") {
            settled = true;
            break;
        }
    }
    assert!(settled, "karac fix did not settle on {file}");
    let check = karac_in(dir, &["check", file]);
    assert!(check.status.success(), "{}", text(&check));
    let run = karac_in(dir, &["__mir-run", file]);
    assert!(run.status.success(), "{}", text(&run));
    String::from_utf8_lossy(&run.stdout).into_owned()
}

#[test]
fn kvlog_a_display_of_questioned_writes_mends_to_a_builder() {
    let dir = scratch("display");
    std::fs::write(
        dir.join("disp.kara"),
        r#"use std::fmt;

struct Recovery {
    replayed: u64,
    dropped: u64,
}

impl fmt::Display for Recovery {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "replayed {}", self.replayed)?;
        if self.dropped > 0 {
            write!(f, ", dropped {} bytes", self.dropped)?;
        }
        f.write_str(".")?;
        Ok(())
    }
}

fn main() {
    let r = Recovery { replayed: 3, dropped: 5 };
    println!("{}", r);
}
"#,
    )
    .unwrap();
    assert_eq!(
        mend_and_run(&dir, "disp.kara"),
        "replayed 3, dropped 5 bytes.\n"
    );
    let fixed = std::fs::read_to_string(dir.join("disp.kara")).unwrap();
    assert!(fixed.contains("let mut out = String.new();"), "{fixed}");
}

#[test]
fn kvlog_rust_io_and_fs_spellings_mend_to_the_kara_library() {
    let dir = scratch("io");
    std::fs::write(
        dir.join("io.kara"),
        r#"use std::fs;
use std::io;
use std::fs::OpenOptions;

fn size(path: &str) -> io::Result<u64> {
    Ok(fs::metadata(path)?.len())
}

fn main() {
    let path = "kvlog-gap-io.bin";
    fs::write(path, b"abc").unwrap();
    let f = OpenOptions::new().append(true).open(path).unwrap();
    drop(f);
    let bytes = fs::read(path).unwrap();
    println!("{} {}", bytes.len(), size(path).unwrap());
    println!("{}", std::path::Path::new(path).exists());
    fs::remove_file(path).unwrap();
    match fs::read("kvlog-gap-missing.bin") {
        Err(e) if e.kind() == io::ErrorKind::NotFound => println!("missing"),
        _ => println!("other"),
    }
}
"#,
    )
    .unwrap();
    assert_eq!(mend_and_run(&dir, "io.kara"), "3 3\ntrue\nmissing\n");
    let fixed = std::fs::read_to_string(dir.join("io.kara")).unwrap();
    for want in [
        "Result[u64, IoError]",
        "fs.write_bytes(",
        "File.options()",
        "fs.read_bytes(",
        "fs.exists(path)",
        "e == IoError.NotFound",
    ] {
        assert!(fixed.contains(want), "no `{want}` in:\n{fixed}");
    }
}

#[test]
fn kvlog_a_prefix_range_cast_and_byte_constant_mend() {
    let dir = scratch("misc");
    std::fs::write(
        dir.join("misc.kara"),
        r#"use std::collections::BTreeMap;

const MAGIC: &[u8] = b"KV\n";

fn keys_with(m: &BTreeMap<String, i64>, p: &str) -> Vec<String> {
    m.range(p.to_string()..)
        .take_while(|(k, _)| k.starts_with(p))
        .map(|(k, _)| k.clone())
        .collect()
}

fn main() {
    let mut m = BTreeMap::new();
    m.insert("b:1".to_string(), 1);
    m.insert("a:1".to_string(), 2);
    m.insert("b:2".to_string(), 3);
    println!("{}", keys_with(&m, "b:").join(","));
    let n: u64 = 7;
    let k = n as u64;
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    println!("{} {}", k, out.len());
}
"#,
    )
    .unwrap();
    assert_eq!(mend_and_run(&dir, "misc.kara"), "b:1,b:2\n7 3\n");
    let fixed = std::fs::read_to_string(dir.join("misc.kara")).unwrap();
    for want in ["range_from(", "const MAGIC: Array[u8, 3]", "let k = n;"] {
        assert!(fixed.contains(want), "no `{want}` in:\n{fixed}");
    }
}

#[test]
fn kvlog_a_package_with_a_rust_test_module_mends_in_one_run() {
    let dir = scratch("pkg");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("kara.toml"),
        "[package]\nname = \"gap_pkg\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/main.kara"),
        r#"mod store;

use crate::store::{self, Store};

fn main() {
    let s = Store::new();
    println!("{} {}", s.total(), store::twice(2));
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("src/store.kara"),
        r#"pub struct Store {
    items: Vec<i64>,
}

impl Store {
    pub fn new() -> Store {
        Store { items: vec![1, 2, 3] }
    }

    pub fn total(&self) -> i64 {
        self.items.iter().sum()
    }
}

pub fn twice(x: i64) -> i64 {
    x * 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn total_adds_items() {
        assert_eq!(Store::new().total(), 6);
        assert!(matches!(Some(twice(1)), Some(2)));
    }
}
"#,
    )
    .unwrap();
    let fix = karac_in(&dir, &["fix"]);
    assert!(
        text(&fix).contains("moved the test module of src/store.kara to src/store_test.kara"),
        "{}",
        text(&fix)
    );
    let check = karac_in(&dir, &["check"]);
    assert!(check.status.success(), "{}", text(&check));
    let store = std::fs::read_to_string(dir.join("src/store.kara")).unwrap();
    assert!(!store.contains("cfg(test)"), "{store}");
    let tests = std::fs::read_to_string(dir.join("src/store_test.kara")).unwrap();
    assert!(tests.contains("test \"total adds items\""), "{tests}");
    let run = karac_in(&dir, &["run", "--interp"]);
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "6 4\n",
        "{}",
        text(&run)
    );
    let test = karac_in(&dir, &["test"]);
    assert!(
        text(&test).contains("\"passed\":1,\"failed\":0"),
        "{}",
        text(&test)
    );
}
