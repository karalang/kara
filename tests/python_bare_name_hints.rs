//! B-2026-12-25-5: bare Python names name the Kara spelling.

use std::process::Command;

fn check(src: &str) -> String {
    let dir = std::env::temp_dir().join(format!("karac-pyname-{}", std::process::id()));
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
fn bare_python_names_hint() {
    assert!(check("fn main() { let c = Counter([1, 2]); }\n").contains("entry(x).or_insert"));
    assert!(check("fn main() { println(hex(255)); }\n").contains("{n:x}"));
    assert!(check("fn main() { let s = reduce([1, 2]); }\n").contains("fold(init, f)"));
}
