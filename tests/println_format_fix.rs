//! B-2026-12-25-13: `println("{}", x)` mend fix.

use std::process::Command;

#[test]
fn println_format_placeholders_mend() {
    let dir = std::env::temp_dir().join(format!("karac-printfmt-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("cell.kara");
    std::fs::write(
        &file,
        "fn main() { let x = 7; println(\"x={} y={}\", x, x + 1); }\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("fix")
        .arg(&file)
        .current_dir(&dir)
        .output()
        .unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    let run = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("__mir-run")
        .arg(&file)
        .current_dir(&dir)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(text.contains("println(f\"x={x} y={x + 1}\")"), "{text}");
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "x=7 y=8");
    let _ = out;
}
