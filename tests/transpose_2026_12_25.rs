//! B-2026-12-25-12 (partial): `Vec[Vec[T]].transpose()`.

use std::process::{Command, Stdio};

#[test]
fn vec_transpose() {
    let src = "fn main() {\n    let m: Vec[Vec[i64]] = [[1, 2, 3], [4, 5, 6]];\n    println(f\"{m.transpose()}\");\n    let r: Vec[Vec[i64]] = [[1, 2], [3]];\n    println(f\"{r.transpose()}\");\n    let e: Vec[Vec[i64]] = Vec.new();\n    println(f\"{e.transpose()}\");\n    let s: Vec[Vec[String]] = [[\"a\".to_string(), \"b\".to_string()], [\"c\".to_string(), \"d\".to_string()]];\n    println(f\"{s.transpose()} {s}\");\n    let n: Vec[Vec[i64]] = [[], [1]];\n    println(f\"{n.transpose()}\");\n}\n";
    let want = "[[1, 4], [2, 5], [3, 6]]\n[[1, 3]]\n[]\n[[a, c], [b, d]] [[a, b], [c, d]]\n[]\n";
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

#[test]
fn transpose_rejects_scalar_vec() {
    let src = "fn main() { let v: Vec[i64] = [1, 2]; println(f\"{v.transpose()}\"); }\n";
    let path =
        std::env::temp_dir().join(format!("karac-transpose-neg-{}.kara", std::process::id()));
    std::fs::write(&path, src).expect("write");
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("check")
        .arg(&path)
        .stdin(Stdio::null())
        .output()
        .expect("karac");
    let _ = std::fs::remove_file(&path);
    assert_ne!(out.status.code(), Some(0), "scalar transpose must reject");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("E0236") && err.contains("no method 'transpose'"),
        "{err}"
    );
    assert!(!err.contains("E0516"), "{err}");
}
