//! LLVM 23's loop vectorizer takes a loop with an early exit, and a search
//! that almost always exits on its first test then runs the vector setup
//! and a four-lane body on every entry: kata 1925's hand-corrected square
//! root ran 4.9 s against 0.5 s with the pass off. karac turns it off
//! (`-enable-early-exit-vectorization=false`, src/backend/mir_aot.rs);
//! `KARAC_MIR_EARLY_EXIT_VEC=1` turns it back on, which this test uses as
//! its control, so a build where the pass no longer fires cannot read as a
//! pass. The optimized IR is read through `KARAC_MIR_OPT_LL`.
#![cfg(feature = "llvm")]

use std::process::Command;

const PROGRAM: &str = r#"fn root(sum: i64) -> i64 {
    let mut c = (sum as f64).sqrt() as i64;
    while c * c > sum { c -= 1; }
    while (c + 1) * (c + 1) <= sum { c += 1; }
    c
}
fn main() {
    let mut check = 0;
    for a in 1..300 {
        for b in 1..300 {
            check = (check * 31 + root(a * a + b * b)) % 1000000007;
        }
    }
    println(f"{check}");
}
"#;

/// Builds the program, with the pass on or off, and returns the optimized
/// IR and the program's output.
fn build(on: bool, tag: &str) -> (String, String) {
    let dir = std::env::temp_dir().join(format!("karac-eev-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("p.kara");
    std::fs::write(&src, PROGRAM).unwrap();
    let exe = dir.join("p");
    let ll = dir.join("opt");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_karac"));
    cmd.env_remove("KARAC_OPT_LEVEL")
        .env("KARAC_AUTO_PAR", "0")
        .env("KARAC_MIR_CARRY_STORE", "report")
        .env("KARAC_MIR_OPT_LL", &ll);
    if on {
        cmd.env("KARAC_MIR_EARLY_EXIT_VEC", "1");
    } else {
        cmd.env_remove("KARAC_MIR_EARLY_EXIT_VEC");
    }
    let built = cmd
        .args(["build", "-O2"])
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let mut ir = String::new();
    for k in 0.. {
        let Ok(text) = std::fs::read_to_string(format!("{}.{k}", ll.display())) else {
            break;
        };
        ir.push_str(&text);
    }
    let out = Command::new(&exe).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (ir, String::from_utf8_lossy(&out.stdout).into_owned())
}

#[test]
fn early_exit_search_loop_is_not_vectorized_by_default() {
    let (on_ir, on_out) = build(true, "on");
    assert!(!on_ir.is_empty(), "no optimized IR was kept");
    assert!(
        on_ir.contains("vector.early.exit"),
        "control: with the pass on, the search loop is vectorized:\n{on_ir}"
    );
    let (off_ir, off_out) = build(false, "off");
    assert!(!off_ir.is_empty(), "no optimized IR was kept");
    assert!(!off_ir.contains("vector.early.exit"), "{off_ir}");
    assert_eq!(on_out, off_out);
}
