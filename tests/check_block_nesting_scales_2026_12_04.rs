//! B-2026-12-03-82: `karac check` took time exponential in block nesting
//! depth (×2 per level: 1.8 s at 26 bare blocks, about 53 s at 30 nested
//! `if`s, never finishing at 100), because the moved-field-refill scan
//! walked every nested block once per enclosing block. Each block is now
//! walked once, so programs nested far deeper than real code check quickly.

use std::process::Command;
use std::time::{Duration, Instant};

fn checks_within(tag: &str, src: &str, limit: Duration) {
    let dir = std::env::temp_dir().join(format!("karac-nesting-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, src).unwrap();
    let start = Instant::now();
    let o = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("check")
        .arg(&f)
        .output()
        .unwrap();
    let took = start.elapsed();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        o.status.success(),
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(took < limit, "{tag}: check took {took:?}");
}

#[test]
fn sixty_nested_bare_blocks_check_quickly() {
    let n = 60;
    let src = format!(
        "fn main() {{\n{}println(1);\n{}}}\n",
        "{\n".repeat(n),
        "}\n".repeat(n)
    );
    checks_within("blocks", &src, Duration::from_secs(20));
}

#[test]
fn sixty_nested_ifs_with_writes_check_quickly() {
    let n = 60;
    let mut src = String::from("fn main() {\n    let a: i64 = 1;\n    let mut s: i64 = 0;\n");
    for k in 0..n {
        src.push_str(&format!("if a < {} {{ s += {k};\n", k + 2));
    }
    src.push_str(&"}\n".repeat(n));
    src.push_str("    println(f\"{s}\");\n}\n");
    checks_within("ifs", &src, Duration::from_secs(20));
}
