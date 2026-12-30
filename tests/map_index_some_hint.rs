//! B-2026-12-30-4: Option patterns over Map indexes get a help-only hint.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn program(src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-map-index-hint-{}-{}",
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

fn rejects(src: &str, hint: bool) {
    let file = program(src);
    let out = karac("check", &file);
    let msg = messages(&out);
    assert!(
        !out.status.success() && msg.contains("E0273"),
        "{src}: {msg}"
    );
    assert_eq!(msg.contains(".get(key)"), hint, "{src}: {msg}");
    let fix = karac("fix", &file);
    assert!(!fix.status.success(), "{src}: {}", messages(&fix));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), src);
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn whole_map_index_patterns_hint_get() {
    for src in [
        "fn main() { let mut m = Map[i64, i64].new(); m.insert(1, 2); if let Some(x) = m[1] { println(x); } }",
        "fn main() { let mut m = Map[i64, i64].new(); m.insert(1, 2); match m[1] { None => { println(\"missing\"); }, _ => {} } }",
        "fn main() { let mut m = SortedMap[i64, i64].new(); m.insert(1, 2); if let Some(x) = m[1] { println(x); } }",
        "fn f(m: ref Map[i64, i64]) { if let Some(x) = m[1] { println(x); } } fn main() { let mut m = Map[i64, i64].new(); m.insert(1, 2); f(m); }",
    ] {
        rejects(src, true);
    }
}

#[test]
fn nested_and_non_map_mismatches_do_not_hint() {
    for src in [
        "fn main() { let mut m = Map[i64, (i64, i64)].new(); m.insert(1, (2, 3)); if let (Some(x), y) = m[1] { println(x); println(y); } }",
        "fn main() { let v = [1, 2]; if let Some(x) = v[0] { println(x); } }",
    ] {
        rejects(src, false);
    }
}

#[test]
fn option_value_and_get_spelling_remain_valid() {
    for src in [
        "fn main() { let mut m = Map[i64, Option[i64]].new(); m.insert(1, Some(2)); if let Some(x) = m[1] { println(x); } }",
        "fn main() { let mut m = Map[i64, i64].new(); m.insert(1, 2); if let Some(x) = m.get(1) { println(x); } }",
    ] {
        let file = program(src);
        let out = karac("check", &file);
        assert!(out.status.success(), "{src}: {}", messages(&out));
        let run = karac("__mir-run", &file);
        assert!(run.status.success(), "{src}: {}", messages(&run));
        assert_eq!(String::from_utf8_lossy(&run.stdout), "2\n");
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
