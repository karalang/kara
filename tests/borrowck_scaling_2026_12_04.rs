//! B-2026-12-03-76 and B-2026-12-04-58: the MIR borrow check's origins
//! dataflow grew with the square or cube of a function's length. N
//! sequential `while a and b` loops revisited every block after each loop
//! once per round of it (200 loops: 425,105 visits of 5,206 blocks, 10.8
//! s), since reverse postorder could reach a loop's exit before its body;
//! and every block kept its own copy of the whole origins map, so N
//! closures that each hold a loan copied N entries into each of N blocks
//! (3200: 19.1 s). The worklist now takes one strongly connected component
//! at a time, and the per-block states share structure.

use std::process::Command;
use std::time::{Duration, Instant};

fn checks_within(tag: &str, src: &str, limit: Duration) {
    let dir = std::env::temp_dir().join(format!(
        "karac-borrowck-scaling-{tag}-{}",
        std::process::id()
    ));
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
fn three_hundred_sequential_loops_check_quickly_b_2026_12_03_76() {
    let mut src = String::from(
        "fn main() {\n    let v: Vec[i64] = [3, 6, 9, 12, 15, 18, 21];\n    let n = v.len();\n    let mut t: i64 = 0;\n",
    );
    for k in 0..300 {
        src.push_str(&format!(
            "    let mut j{k} = 0;\n    let mut c{k} = 0;\n    while j{k} < n and c{k} < {} {{\n        if v[j{k}] % {} == 0 {{\n            c{k} += 1;\n        }}\n        t += v[j{k}];\n        j{k} += 1;\n    }}\n",
            k % 5 + 1,
            k % 4 + 2
        ));
    }
    src.push_str("    println(f\"{t}\");\n}\n");
    checks_within("loops", &src, Duration::from_secs(10));
}

#[test]
fn two_thousand_closures_holding_a_loan_check_quickly_b_2026_12_04_58() {
    let mut src =
        String::from("fn main() {\n    let a = env.args().len() as i64;\n    let mut s = 0;\n");
    for k in 0..2000 {
        src.push_str(&format!(
            "    let c{k} = |y: i64| y * {k} + a;\n    s = (s + c{k}({k})) % 1000003;\n"
        ));
    }
    src.push_str("    println(f\"{s}\");\n}\n");
    checks_within("closures", &src, Duration::from_secs(30));
}
