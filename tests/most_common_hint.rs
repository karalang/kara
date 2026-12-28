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
    assert!(!out.status.success(), "unsupported method should fail");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("E0236"), "{text}");
    assert!(text.contains("take(n)"), "{text}");
    assert!(text.contains("ties have no insertion order"), "{text}");
    std::fs::write(
        &file,
        "fn main() { let mut m = Map.new(); m.insert(1, 2); m.insert(2, 5); let top: Vec[(i64,i64)] = m.entries().sorted_by(|a,b| b.1.cmp(a.1)).into_iter().take(1).collect(); println(top); }\n",
    )
    .unwrap();
    let run = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("__mir-run")
        .arg(&file)
        .current_dir(&dir)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "[(2, 5)]");
}
