//! B-2026-12-24-13: `SortedMap.rank(key)` counts keys below `key`.

use std::process::{Command, Stdio};

#[test]
fn sortedmap_rank_counts_below() {
    let src = "fn main() {\n    let mut m: SortedMap[i64, i64] = SortedMap.new();\n    m[10] = 1;\n    m[20] = 2;\n    m[30] = 3;\n    println(f\"{m.rank(0)} {m.rank(10)} {m.rank(15)} {m.rank(30)} {m.rank(99)}\");\n    let e: SortedMap[i64, i64] = SortedMap.new();\n    println(f\"{e.rank(5)}\");\n}\n";
    let want = "0 0 1 2 3\n0\n";
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    };
    for b in backends {
        let path = std::env::temp_dir().join(format!(
            "karac-sortedmap-rank-{b}-{}.kara",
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
