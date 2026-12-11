//! B-2026-12-05-5: `!p` on a borrowed integer (`p: ref i64` from
//! `nums.iter()`) took the parser's fix to `not p` and then stopped at
//! E0209 "unary 'not' requires 'bool', found 'ref i64'" with no fix; on a
//! plain `i64` the follow-up fix writes `~p`. Kata 3314's star arm.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

fn write(name: &str, src: &str) -> String {
    let path = std::env::temp_dir().join(format!("karac-{name}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    path.to_str().unwrap().to_string()
}

#[test]
fn not_on_a_borrowed_integer_gets_the_bitwise_fix() {
    let path = write(
        "kata-3314-not-borrowed-int",
        "fn flip(flag: ref bool) -> bool { not flag }

fn main() {
    let nums = [1, 2, 3].to_vec();
    let total = nums.iter().map(|p| not p).sum();
    let arr = [1, 2, 3];
    let ys: Vec[i64] = arr.iter().map(|p| not p).collect();
    println(f\"{total} {ys} {flip(true)}\");
}
",
    );
    let before = karac(&["check", &path]);
    let err = String::from_utf8_lossy(&before.stdout).to_string()
        + &String::from_utf8_lossy(&before.stderr);
    assert!(!before.status.success(), "{err}");
    assert!(
        err.contains("unary 'not' requires 'bool', found 'i64'"),
        "{err}"
    );
    assert!(
        err.contains("the bitwise complement of an integer is `~`"),
        "{err}"
    );

    let fixed = karac(&["fix", &path]);
    assert!(
        fixed.status.success(),
        "{}{}",
        String::from_utf8_lossy(&fixed.stdout),
        String::from_utf8_lossy(&fixed.stderr)
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("map(|p| ~p)"), "{text}");

    let run = karac(&["__mir-run", &path]);
    assert!(
        run.status.success(),
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "-9 [-2, -3, -4] false\n"
    );
    let _ = std::fs::remove_file(&path);
}
