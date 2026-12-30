//! B-2026-12-30-2: Python tuple indexing `e[1]` mends to `e.1`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn program(src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-tupidx-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("cell.kara");
    std::fs::write(&file, src).unwrap();
    file
}

fn karac(cmd: &str, file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(cmd)
        .arg(file)
        .current_dir(file.parent().unwrap())
        .output()
        .unwrap()
}

fn messages(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn tuple_index_mends_to_field() {
    let file = program("fn main() { let e = (1, 2); println(e[1]); }\n");
    let out = karac("check", &file);
    assert!(!out.status.success(), "{}", messages(&out));
    assert!(messages(&out).contains("`.1`"), "{}", messages(&out));
    let out = karac("fix", &file);
    assert!(out.status.success(), "{}", messages(&out));
    let fixed = std::fs::read_to_string(&file).unwrap();
    assert!(fixed.contains("e.1"), "{fixed}");
    let out = karac("__mir-run", &file);
    assert!(out.status.success(), "{}", messages(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "2");
}

#[test]
fn unsafe_tuple_index_forms_are_not_rewritten() {
    for src in [
        "fn main() { let e = (1, 2); println((e)[1]); }\n",
        "fn main() { let e = (1, 2); println(e[/* keep */1]); }\n",
        "fn main() { let e = (1, 2); println(e[18446744073709551617]); }\n",
        "fn main() { let e = (1, 2); println(e[5]); }\n",
    ] {
        let file = program(src);
        let _ = karac("fix", &file);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), src);
    }
}
