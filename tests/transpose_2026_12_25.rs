//! B-2026-12-25-12 (partial): `Vec[Vec[T]].transpose()`.

use std::process::{Command, Stdio};

#[test]
fn vec_transpose() {
    let src = "fn main() {\n    let m: Vec[Vec[i64]] = [[1, 2, 3], [4, 5, 6]];\n    println(f\"{m.transpose()}\");\n    let r: Vec[Vec[i64]] = [[1, 2], [3]];\n    println(f\"{r.transpose()}\");\n    let e: Vec[Vec[i64]] = Vec.new();\n    println(f\"{e.transpose()}\");\n}\n";
    let want = "[[1, 4], [2, 5], [3, 6]]\n[[1, 3]]\n[]\n";
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    };
    for b in backends {
        let path =
            std::env::temp_dir().join(format!("karac-transpose-{b}-{}.kara", std::process::id()));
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
