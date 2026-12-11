//! B-2026-12-05-6: `need == [0; 4]` with `need: Array[i32, 4]` passed
//! `karac check` and every backend stopped with "invalid MIR: binary
//! operands of different types i32 and i64": a repeat literal compared
//! with an array kept its literal's default `i64`. Kata 3348's solution
//! compares `pre[n] == [0; 4]` over a `Vec[Array[i32, 4]]`.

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
fn a_repeat_literal_compared_with_an_array_takes_its_element_type() {
    let path = write(
        "kata-3348-repeat-compare",
        "fn main() {
    let need: Array[i32, 4] = [0, 0, 0, 0];
    let pre: Vec[Array[i32, 4]] = [need].to_vec();
    let v: Vec[i32] = [0, 0].to_vec();
    println(f\"{need == [0; 4]} {[0; 4] == need} {need != [0; 4]} {need == [1; 4]} {pre[0] == [0; 4]} {v == [0; 2]}\");
}
",
    );
    let run = karac(&["__mir-run", &path]);
    assert!(
        run.status.success(),
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "true true false false true true\n"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_repeat_literal_of_the_wrong_count_is_refused() {
    let path = write(
        "kata-3348-repeat-count",
        "fn main() {
    let need: Array[i32, 4] = [0, 0, 0, 0];
    println(f\"{need == [0; 3]}\");
}
",
    );
    let check = karac(&["check", &path]);
    let out = String::from_utf8_lossy(&check.stdout).to_string()
        + &String::from_utf8_lossy(&check.stderr);
    assert!(!check.status.success(), "{out}");
    assert!(
        out.contains("repeat-literal count 3 does not match expected array length 4"),
        "{out}"
    );
    let _ = std::fs::remove_file(&path);
}
