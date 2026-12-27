//! B-2026-12-25-5: `most_common` names the Kara spelling.

use std::process::Command;

#[test]
fn most_common_hints() {
    let dir = std::env::temp_dir().join(format!("karac-mc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("cell.kara");
    std::fs::write(
        &file,
        "fn main() { let mut m = Map.new(); m.insert(1, 2); println(m.most_common(1)); }\n",
    )
    .unwrap();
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
    assert!(text.contains("E0236"), "{text}");
    assert!(text.contains("take(n)"), "{text}");
}
