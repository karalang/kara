//! B-2026-12-24-3: `PriorityQueue.remove(value) -> bool` removes one
//! occurrence of an exact value, on every backend.

use std::process::{Command, Stdio};

#[test]
fn priority_queue_remove_exact_value() {
    let src = "fn main() {\n    let mut lo: PriorityQueue[i64] = PriorityQueue.new();\n    for v in [3, 1, 4, 1, 5, 9, 2, 6] { lo.push(v); }\n    println(f\"{lo.remove(3)} {lo.remove(3)} {lo.remove(1)} {lo.len()}\");\n    println(f\"{lo.into_sorted_vec()}\");\n    let mut hi: PriorityQueue[i64] = PriorityQueue.max_first();\n    for v in [3, 1, 4, 1, 5] { hi.push(v); }\n    println(f\"{hi.remove(5)} {hi.remove(7)}\");\n    println(f\"{hi.into_sorted_vec()}\");\n    let mut words: PriorityQueue[String] = PriorityQueue.new();\n    words.push(\"pear\".to_string());\n    words.push(\"apple\".to_string());\n    words.push(\"pear\".to_string());\n    println(f\"{words.remove(\"pear\")} {words.len()}\");\n    println(f\"{words.into_sorted_vec()}\");\n    let mut empty: PriorityQueue[i64] = PriorityQueue.new();\n    println(f\"{empty.remove(1)}\");\n}\n";
    let want = "true false true 6\n[1, 2, 4, 5, 6, 9]\ntrue false\n[4, 3, 1, 1]\ntrue 2\n[apple, pear]\nfalse\n";
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    };
    for b in backends {
        let path =
            std::env::temp_dir().join(format!("karac-pq-remove-{b}-{}.kara", std::process::id()));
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
