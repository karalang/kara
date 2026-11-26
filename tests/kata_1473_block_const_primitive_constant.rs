//! B-2026-12-04-9: a constant declared in a block could not use a primitive
//! type's associated constant. Kata 1473's Rust solution opens with
//! LeetCode's usual `const INF: i32 = i32::MAX / 2;`, and `karac fix`
//! carries it to `i32.MAX / 2`, which check refused as "the constant `INF`
//! cannot use `i32`", a local binding, though the same line at module scope
//! is accepted and design.md § Constants names `i64.MAX` as a constant an
//! initializer may use. A primitive type is never a binding's name, so the
//! block constant's local-name refusal now passes it over.

use std::path::PathBuf;
use std::process::Command;

fn karac() -> Command {
    Command::new(env!("CARGO_BIN_EXE_karac"))
}

fn fixture(tag: &str, src: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "karac-block-const-primitive-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.kara");
    std::fs::write(&path, src).unwrap();
    (dir, path)
}

/// `karac check`'s success and output, and `karac __mir-run`'s stdout.
fn check_and_run(tag: &str, src: &str) -> (bool, String, String) {
    let (dir, path) = fixture(tag, src);
    let check = karac().arg("check").arg(&path).output().unwrap();
    let run = karac().arg("__mir-run").arg(&path).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (
        check.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&check.stdout),
            String::from_utf8_lossy(&check.stderr)
        ),
        String::from_utf8_lossy(&run.stdout).into_owned(),
    )
}

/// Kata 1473's line, and the other primitive constants beside it.
#[test]
fn a_block_constant_uses_a_primitive_types_constant() {
    let src = "fn main() {
    const INF: i32 = i32.MAX / 2;
    const LOW: i64 = i64.MIN + 1;
    const TOP: u8 = u8.MAX;
    const BIG: f64 = f64.MAX / 2.0;
    println(f\"{INF} {LOW} {TOP} {BIG > 1.0}\");
}
";
    let (ok, out, run) = check_and_run("primitive", src);
    assert!(
        ok,
        "check refused a primitive's constant in a block constant:\n{out}"
    );
    assert_eq!(run, "1073741823 -9223372036854775807 255 true\n");
}

/// A local is still refused, beside a primitive's constant.
#[test]
fn a_block_constant_still_refuses_a_local() {
    let src = "fn main() {
    let n: i32 = 3;
    const BAD: i32 = i32.MAX / n;
    println(f\"{BAD}\");
}
";
    let (ok, out, _) = check_and_run("local", src);
    assert!(!ok, "check accepted a local in a block constant:\n{out}");
    assert!(out.contains("the constant `BAD` cannot use `n`"), "{out}");
    assert!(!out.contains("cannot use `i32`"), "{out}");
}
