//! B-2026-12-25-5: `float("inf")` names `f64.INFINITY`.

use std::process::Command;

#[test]
fn float_inf_hints() {
    let dir = std::env::temp_dir().join(format!("karac-finf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("cell.kara");
    std::fs::write(&file, "fn main() { let x = float(\"inf\"); println(x); }\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("check")
        .arg(&file)
        .current_dir(&dir)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{text}");
    assert!(
        text.contains("E0100") && text.contains("f64.INFINITY"),
        "{text}"
    );
}
