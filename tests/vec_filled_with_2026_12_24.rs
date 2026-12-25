//! B-2026-12-24-12: `Vec.filled_with(n, f)` computes each element
//! from its index, as `Vec.from_fn` does, on every backend.

use std::process::{Command, Stdio};

#[test]
fn vec_filled_with_index() {
    let src = "fn main() {\n    let v: Vec[i64] = Vec.filled_with(5, |i| i * i);\n    println(f\"{v}\");\n    let w: Vec[i64] = Vec.filled_with(3, |_| 7);\n    println(f\"{w}\");\n    let e: Vec[i64] = Vec.filled_with(-2, |i| i);\n    println(f\"{e} {e.len()}\");\n    let mut n = 0;\n    let s: Vec[String] = Vec.filled_with(3, |i| { n += 1; f\"{i}:{n}\" });\n    println(f\"{s}\");\n}\n";
    let want = "[0, 1, 4, 9, 16]\n[7, 7, 7]\n[] 0\n[0:1, 1:2, 2:3]\n";
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    };
    for b in backends {
        let path = std::env::temp_dir().join(format!(
            "karac-vec-filled-with-{b}-{}.kara",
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
