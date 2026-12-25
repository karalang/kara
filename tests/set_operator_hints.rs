//! B-2026-12-25-13 (slice): Set `&` / `|` / `-` name
//! intersection / union / difference.

use std::process::Command;

fn check(src: &str) -> String {
    let dir = std::env::temp_dir().join(format!("karac-setop-{}", std::process::id()));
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
fn set_operators_name_the_methods() {
    let pre = "fn main() { let a = Set.from([1, 2]); let b = Set.from([2]); ";
    assert!(check(&format!("{pre} println(a & b); }}\n")).contains("a.intersection(b)"));
    assert!(check(&format!("{pre} println(a | b); }}\n")).contains("a.union(b)"));
    assert!(check(&format!("{pre} println(a - b); }}\n")).contains("a.difference(b)"));
}
