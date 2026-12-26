//! B-2026-12-24-14: `Vec.combinations_eager(k)` / `Vec.permutations_eager()`.

use std::process::{Command, Stdio};

#[test]
fn vec_combinations_and_permutations() {
    let src = "fn main() {\n    let v: Vec[i64] = [1, 2, 3];\n    println(f\"{v.combinations_eager(2)}\");\n    println(f\"{v.combinations_eager(0)} {v.combinations_eager(4)} {v.combinations_eager(-1)}\");\n    println(f\"{v.permutations_eager()}\");\n    let e: Vec[i64] = Vec.new();\n    println(f\"{e.permutations_eager()} {e.combinations_eager(0)}\");\n    println(f\"{v} {v.combinations_eager(3)}\");\n}\n";
    let want = "[[1, 2], [1, 3], [2, 3]]\n[[]] [] []\n[[1, 2, 3], [1, 3, 2], [2, 1, 3], [2, 3, 1], [3, 1, 2], [3, 2, 1]]\n[[]] [[]]\n[1, 2, 3] [[1, 2, 3]]\n";
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    };
    for b in backends {
        let path = std::env::temp_dir().join(format!(
            "karac-combinations-{b}-{}.kara",
            std::process::id()
        ));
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
