//! B-2026-12-26-1: a native numeric method's literal peer has the
//! promoted type in typed HIR, not the synthesized default i64.

use std::path::{Path, PathBuf};
use std::process::Command;

const SOURCE: &str = r#"fn main() {
    let a: i128 = 170141183460469231731687303715884105677;
    println(a.gcd(a));
    println(a.gcd(170141183460469231731687303715884105677));
    println(a.min(a));
    println(a.min(170141183460469231731687303715884105677));
    println(a.abs_diff(a));
    println(a.abs_diff(170141183460469231731687303715884105677));
    println(a.div_euclid(a));
    println(a.div_euclid(170141183460469231731687303715884105677));
    println(a.rem_euclid(a));
    println(a.rem_euclid(170141183460469231731687303715884105677));
    println(a.gcd(-170141183460469231731687303715884105677));
    let u: u128 = 170141183460469231731687303715884105677;
    println(u.gcd(u));
    println(u.gcd(170141183460469231731687303715884105677));
    println(u.gcd(170141183460469231731687303715884105677u128));
    let high: u128 = 340282366920938463463374607431768211297;
    println(high.gcd(340282366920938463463374607431768211297));
    println(high.gcd(340282366920938463463374607431768211297u128));
    println(high.abs_diff(340282366920938463463374607431768211297));
    let mut f: f64 = 1.5;
    f += 1;
    println(f * 2);
    println(-2 + f);
    println(f + 2.0);
}
"#;
const WANT: &str = concat!(
    "170141183460469231731687303715884105677\n",
    "170141183460469231731687303715884105677\n",
    "170141183460469231731687303715884105677\n",
    "170141183460469231731687303715884105677\n",
    "0\n0\n1\n1\n0\n0\n",
    "170141183460469231731687303715884105677\n",
    "170141183460469231731687303715884105677\n",
    "170141183460469231731687303715884105677\n",
    "170141183460469231731687303715884105677\n",
    "340282366920938463463374607431768211297\n",
    "340282366920938463463374607431768211297\n0\n",
    "5.0\n0.5\n4.5\n",
);

fn program(tag: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-wide-native-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("main.kara");
    std::fs::write(&path, source).expect("write");
    path
}

fn karac(mode: &str, file: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(mode)
        .arg(file)
        .output()
        .expect("karac")
}

fn assert_result(out: std::process::Output, lane: &str) {
    assert!(
        out.status.success(),
        "{lane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), WANT, "{lane}");
}

#[test]
fn wide_native_literal_interp() {
    let file = program("interp", SOURCE);
    assert_result(karac("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn wide_native_literal_still_rejects_out_of_range() {
    let file = program(
        "range",
        "fn main() { let a: i128 = 5; println(a.gcd(340282366920938463463374607431768211297)); }",
    );
    let out = karac("check", &file);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("out of range"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[cfg(feature = "llvm")]
#[test]
fn wide_native_literal_compiled() {
    let file = program("compiled", SOURCE);
    for lane in ["__mir-llvm-run", "run"] {
        assert_result(karac(lane, &file), lane);
    }
    let dir = file.parent().unwrap();
    let exe = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .args(["build", "main.kara", "-o"])
        .arg(&exe)
        .output()
        .expect("build");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_result(Command::new(exe).output().expect("AOT exe"), "AOT");
    let _ = std::fs::remove_dir_all(dir);
}
