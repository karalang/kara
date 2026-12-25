//! B-2026-12-24-8: `let mut v = m.entry(k).or_insert(0)` warns.

use std::process::Command;

fn check(src: &str) -> String {
    let dir = std::env::temp_dir().join(format!("karac-entrycopy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("cell.kara");
    std::fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("check")
        .arg(&file)
        .current_dir(&dir)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn let_mut_or_insert_warns_and_plain_let_does_not() {
    let out = check(
        "fn main() { let mut m = Map.new(); let mut v = m.entry(1).or_insert(0); v += 1; println(m.get(1) ?? 0); }\n",
    );
    assert!(out.contains("never reach the map"), "{out}");
    let out = check(
        "fn main() { let mut m = Map.new(); let v = m.entry(1).or_insert(0); *v += 1; println(m.get(1) ?? 0); }\n",
    );
    assert!(!out.contains("never reach the map"), "{out}");
}
