//! B-2026-12-25-13: `println("{}", x)` mend fix.

use std::process::Command;

struct Mended {
    fixed: bool,
    clean: bool,
    text: String,
    output: Option<String>,
}

fn fix(src: &str) -> Mended {
    let dir = std::env::temp_dir().join(format!("karac-printfmt-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("cell.kara");
    std::fs::write(&file, src).unwrap();
    let karac = env!("CARGO_BIN_EXE_karac");
    let out = Command::new(karac)
        .arg("fix")
        .arg(&file)
        .current_dir(&dir)
        .output()
        .unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    let check = Command::new(karac)
        .arg("check")
        .arg(&file)
        .output()
        .unwrap();
    let output = if check.status.success() {
        let run = Command::new(karac)
            .arg("__mir-run")
            .arg(&file)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{text}\n{}",
            String::from_utf8_lossy(&run.stderr)
        );
        Some(String::from_utf8(run.stdout).unwrap())
    } else {
        None
    };
    let _ = std::fs::remove_dir_all(&dir);
    Mended {
        fixed: out.status.success(),
        clean: check.status.success(),
        text,
        output,
    }
}

#[test]
fn println_format_placeholders_mend() {
    let m = fix("fn main() { let x = 7; println(\"x={} y={}\", x, x + 1); }\n");
    assert!(m.fixed && m.clean, "{}", m.text);
    assert!(
        m.text.contains("println(f\"x={x} y={x + 1}\")"),
        "{}",
        m.text
    );
    assert_eq!(m.output.as_deref(), Some("x=7 y=8\n"));
    // Controls: unsupported formats or labelled arguments receive no edit.
    for src in [
        "fn main() { let x = 7; print(\"{}\", x); }\n",
        "fn main() { let x = 7; println(\"{} {}\", x); }\n",
        "fn main() { let x = 7; println(\"{:?}\", x); }\n",
        "fn main() { let x = 7; println(\"{{}} {}\", x); }\n",
        "fn main() { let x = 7; println(\"a\\n{}\", x); }\n",
        "fn main() { let x = 7; println(\"a\\t{}\", x); }\n",
        "fn main() { let x = 7; println(fmt: \"{}\", x); }\n",
        "fn main() { let x = 7; println(\"{}\", value: x); }\n",
    ] {
        let m = fix(src);
        assert!(!m.fixed && !m.clean, "{src} -> {}", m.text);
        assert_eq!(m.text, src);
    }
    // Plain Python multi-arg print still mends and prints both values.
    let m = fix("fn main() { print(1, 2); }\n");
    assert!(m.fixed && m.clean, "{}", m.text);
    assert!(m.text.contains("println(f\"{1} {2}\")"), "{}", m.text);
    assert_eq!(m.output.as_deref(), Some("1 2\n"));
}
