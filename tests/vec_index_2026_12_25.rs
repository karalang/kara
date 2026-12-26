//! B-2026-12-25-11 (partial): `Vec.position(x)` first matching index.

use std::process::{Command, Stdio};

#[test]
fn vec_index_first_match() {
    let src = "fn main() {\n    let v: Vec[i64] = [10, 20, 20, 30];\n    println(f\"{v.position(20)} {v.position(99)} {v.position(10)}\");\n    let w: Vec[String] = [\"a\".to_string(), \"b\".to_string()];\n    let a: Array[i64, 3] = [5, 6, 6];\n    println(f\"{a.position(6)} {v[1..3].position(20)} {v[0..0].position(10)}\");\n    println(f\"{w.position(\"b\")} {w.position(\"z\")}\");\n}\n";
    let want = "Some(1) None Some(0)\nSome(1) Some(0) None\nSome(1) None\n";
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    };
    for b in backends {
        let path =
            std::env::temp_dir().join(format!("karac-vec-index-{b}-{}.kara", std::process::id()));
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
