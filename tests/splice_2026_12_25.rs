//! B-2026-12-25-12 (partial): `Vec.splice(at, items)`.

use std::process::{Command, Stdio};

#[test]
fn vec_splice() {
    let src = "fn main() {\n    let mut v: Vec[i64] = [1, 4];\n    v.splice(1, [2, 3]);\n    println(f\"{v}\");\n    v.splice(0, [0]);\n    v.splice(5, [5]);\n    v.splice(3, Vec.new());\n    println(f\"{v}\");\n    let mut w: Vec[String] = [\"a\".to_string()];\n    w.splice(1, [\"b\".to_string(), \"c\".to_string()]);\n    println(f\"{w}\");\n}\n";
    let want = "[1, 2, 3, 4]\n[0, 1, 2, 3, 4, 5]\n[a, b, c]\n";
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    };
    for b in backends {
        let path =
            std::env::temp_dir().join(format!("karac-splice-{b}-{}.kara", std::process::id()));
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
