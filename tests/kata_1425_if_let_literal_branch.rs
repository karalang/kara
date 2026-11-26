//! B-2026-12-04-12: `b + if let Some(j) = o { v[j] } else { 0 }` with `v:
//! Vec[i32]` was refused, "type mismatch in branches: expected 'i32',
//! found 'i64'", though the same `if let` checked against an `i32` and the
//! same join written as an `if` both check clean (kata 1425's Rust
//! solution, `dp[i] = nums[i] + if let Some(&j) = dq.front() { dp[j].max(0)
//! } else { 0 }`). An `if let` whose type is inferred now gives an
//! unsuffixed literal tail the other branch's number when it fits, as an
//! `if` does.

use std::path::PathBuf;
use std::process::Command;

fn karac() -> Command {
    Command::new(env!("CARGO_BIN_EXE_karac"))
}

fn fixture(tag: &str, src: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "karac-if-let-literal-branch-{tag}-{}-{}",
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

/// The literal takes the other branch's number, in either branch, and an
/// `f32` too.
#[test]
fn an_if_let_literal_branch_takes_its_siblings_number() {
    let src = "fn main() {
    let v: Vec[i32] = [7, 8].to_vec();
    let b: i32 = 2;
    let o: Option[i64] = Some(1);
    let none: Option[i64] = None;
    let x = b + if let Some(j) = o { v[j].max(0) } else { 0 };
    let y = b + if let Some(j) = none { v[j] } else { 0 };
    let z = b + if let Some(_) = none { 5 } else { v[0] };
    let f: f32 = 1.5;
    let w = f * if let Some(_) = o { 2.0 } else { f };
    let n: i32 = x + y + z;
    println(f\"{n} {w}\");
}
";
    let (ok, out, stdout) = check_and_run("number", src);
    assert!(ok, "expected a clean check, got:\n{out}");
    assert_eq!(stdout, "21 3.0\n");
}

/// A literal that does not fit the other branch is still refused.
#[test]
fn an_if_let_literal_branch_that_does_not_fit_is_refused() {
    let src = "fn main() {
    let c: u8 = 3;
    let o: Option[i64] = Some(1);
    let x = c + if let Some(_) = o { c } else { 300 };
    println(f\"{x}\");
}
";
    let (ok, out, _) = check_and_run("wide", src);
    assert!(!ok, "expected a refusal, got a clean check:\n{out}");
}
