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
fn none_over_scalar_is_not_mended_to_binding() {
    for src in [
        "fn main() { let x = 1; if let None = x { println(1); } }\n",
        "fn main() { let x = 1; while let None = x { println(1); } }\n",
        "fn main() { let x = 1; let None = x else { return; }; }\n",
    ] {
        let file = program(src);
        let _ = karac("fix", &file);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), src);
    }
}
