//! B-2026-12-24-2: `VecDeque.from(Vec)` builds a deque front to back
//! in the vector's order, on every backend.

use std::process::{Command, Stdio};

#[test]
fn vecdeque_from_vec() {
    let src = "fn main() {\n    let mut d: VecDeque[i64] = VecDeque.from([1, 2, 3].to_vec());\n    d.push_back(4);\n    d.push_front(0);\n    println(f\"{d} {d.len()}\");\n    println(f\"{d.pop_front()} {d.pop_back()} {d}\");\n    let e: VecDeque[i64] = VecDeque.from(Vec.new());\n    println(f\"{e} {e.is_empty()}\");\n    let w: VecDeque[String] = VecDeque.from([\"a\".to_string(), \"b\".to_string()].to_vec());\n    println(f\"{w}\");\n}\n";
    let want = "[0, 1, 2, 3, 4] 5\nSome(0) Some(4) [1, 2, 3]\n[] true\n[a, b]\n";
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    };
    for b in backends {
        let path = std::env::temp_dir().join(format!(
            "karac-vecdeque-from-{b}-{}.kara",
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
