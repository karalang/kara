//! B-2026-12-25-5: bare Python names name the Kara spelling.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn program(src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-pyname-{}-{}",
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
fn some_over_map_index_hints_get() {
    let file = program(
        "fn main() { let mut m = Map.new(); m.insert(1, 2); if let Some(j) = m[1] { println(j); } }\n",
    );
    let out = karac("check", &file);
    assert!(!out.status.success(), "{}", messages(&out));
    assert!(messages(&out).contains(".get(key)"), "{}", messages(&out));
}

#[test]
fn nested_pattern_gets_no_map_hint() {
    let file = program(
        "fn main() { let mut m = Map.new(); m.insert(1, 2); if let (Some(x), y) = m[1] { println(x); } }\n",
    );
    let out = karac("check", &file);
    assert!(!messages(&out).contains(".get(key)"), "{}", messages(&out));
}
