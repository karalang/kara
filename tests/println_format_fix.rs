//! B-2026-12-25-13: `println("{}", x)` mend fix.

use std::process::Command;

fn fix(src: &str) -> (bool, String) {
    let dir = std::env::temp_dir().join(format!("karac-printfmt-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("cell.kara");
    std::fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("fix")
        .arg(&file)
        .current_dir(&dir)
        .output()
        .unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (out.status.success(), text)
}

#[test]
fn println_format_placeholders_mend() {
    let (ok, text) = fix("fn main() { let x = 7; println(\"x={} y={}\", x, x + 1); }\n");
    assert!(text.contains("println(f\"x={x} y={x + 1}\")"), "{text}");
    let _ = ok;
    // Controls: not rewritten as interpolation.
    for src in [
        "fn main() { let x = 7; print(\"{}\", x); }\n",
        "fn main() { let x = 7; println(\"{} {}\", x); }\n",
        "fn main() { let x = 7; println(\"{:?}\", x); }\n",
        "fn main() { let x = 7; println(\"a\\n{}\", x); }\n",
    ] {
        let (_, text) = fix(src);
        assert!(!text.contains("f\""), "{src} -> {text}");
    }
    // Plain Python multi-arg print still mends.
    let (_, text) = fix("fn main() { print(1, 2); }\n");
    assert!(text.contains("println(f\"{1} {2}\")"), "{text}");
}
