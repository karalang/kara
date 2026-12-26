//! B-2026-12-24-7: `Vec.lower_bound` / `upper_bound` name
//! `partition_point` in the E0236 diagnostic.

use std::process::Command;

fn check(src: &str) -> String {
    let dir = std::env::temp_dir().join(format!("karac-lb-{}", std::process::id()));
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
    assert!(!out.status.success(), "unknown method should fail");
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(diagnostic.contains("E0236"), "{diagnostic}");
    diagnostic
}

#[test]
fn lower_and_upper_bound_name_partition_point() {
    let out = check("fn main() { let v = [1, 2, 3]; println(v.lower_bound(2)); }\n");
    assert!(out.contains("partition_point(|t| *t < value)"), "{out}");
    let out = check("fn main() { let v = [1, 2, 3]; println(v.upper_bound(2)); }\n");
    assert!(out.contains("partition_point(|t| *t <= value)"), "{out}");
    let out =
        check("fn main() { let v = [1, 2, 3]; let s = v[0..2]; println(s.lower_bound(2)); }\n");
    assert!(out.contains("partition_point(|t| *t < value)"), "{out}");
    let out =
        check("fn main() { let v = [1, 2, 3]; let s = v[0..2]; println(s.upper_bound(2)); }\n");
    assert!(out.contains("partition_point(|t| *t <= value)"), "{out}");
}
