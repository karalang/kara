//! B-2026-12-24-10: `Vec.reversed()` and `String.reversed()` return
//! reversed copies, leaving the originals untouched.

use std::process::{Command, Stdio};

#[test]
fn vec_and_string_reversed_copies() {
    let src = "fn main() {\n    let v: Vec[char] = ['a', 'b', 'c'];\n    println(f\"{v.reversed()} {v}\");\n    let w: Vec[String] = [\"x\".to_string(), \"y\".to_string()];\n    println(f\"{w.reversed()} {w}\");\n    let e: Vec[i64] = Vec.new();\n    println(f\"{e.reversed()}\");\n    let t = \"abc\";\n    println(f\"{t.reversed()} {t}\");\n    let u = \"aé𝄞\";\n    println(f\"{u.reversed()}\");\n}\n";
    let want = "[c, b, a] [a, b, c]\n[y, x] [x, y]\n[]\ncba abc\n𝄞éa\n";
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    };
    for b in backends {
        let path =
            std::env::temp_dir().join(format!("karac-reversed-{b}-{}.kara", std::process::id()));
        std::fs::write(&path, src).expect("write");
        let out = Command::new(env!("CARGO_BIN_EXE_karac"))
            .arg(b)
            .arg(&path)
            .stdin(Stdio::null())
            .output()
            .expect("karac");
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).as_ref()
            ),
            (Some(0), want),
            "{b}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
