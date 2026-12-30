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
    assert_eq!(fixed, "fn main() { let e = (1, 2); println(e.1); }\n");
    let out = karac("__mir-run", &file);
    assert!(out.status.success(), "{}", messages(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "2");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn tuple_index_mends_actual_map_entry_pair() {
    let src = "fn main() { let mut m: Map[i64, i64] = Map.new(); m.insert(3, 7); for e in m.iter() { println(e[1]); } }\n";
    let file = program(src);
    let check = karac("check", &file);
    assert!(!check.status.success(), "{}", messages(&check));
    assert!(
        messages(&check).contains("E0275") && messages(&check).contains("`.1`"),
        "{}",
        messages(&check)
    );
    let fixed = karac("fix", &file);
    assert!(fixed.status.success(), "{}", messages(&fixed));
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        src.replace("e[1]", "e.1")
    );
    let out = karac("__mir-run", &file);
    assert!(out.status.success(), "{}", messages(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "7\n");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn unsafe_tuple_index_forms_are_not_rewritten() {
    for index in [
        "(e)[1]",
        "e[/* keep */1]",
        "e[18446744073709551617]",
        "e[5]",
        "e[-1]",
        "e[i]",
        "e[1i32]",
        "e[ 1 ]",
    ] {
        let src =
            format!("fn main() {{ let e: (i64, i64) = (1, 2); let i = 1; println({index}); }}\n");
        let file = program(&src);
        let check = karac("check", &file);
        assert!(!check.status.success(), "{index}: {}", messages(&check));
        assert!(
            messages(&check).contains("E0275"),
            "{index}: {}",
            messages(&check)
        );
        let fixed = karac("fix", &file);
        assert!(!fixed.status.success(), "{index}: {}", messages(&fixed));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), src);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

#[test]
fn valid_vector_and_map_indices_remain_valid() {
    let src = "fn main() { let v: Vec[i64] = [4, 5]; let mut m: Map[i64, i64] = Map.new(); m.insert(1, 8); println(v[1]); println(m[1]); }\n";
    let file = program(src);
    let fixed = karac("fix", &file);
    assert!(fixed.status.success(), "{}", messages(&fixed));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), src);
    let out = karac("__mir-run", &file);
    assert!(out.status.success(), "{}", messages(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "5\n8\n");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
