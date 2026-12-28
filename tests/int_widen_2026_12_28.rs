//! B-2026-12-24-9: `widen()` on integers, interp + JIT + AOT.
#[cfg(feature = "llvm")]
use std::path::PathBuf;
#[cfg(feature = "llvm")]
use std::process::Command;
const PROGRAM: &str = "fn main() {
    let n: i64 = 10;
    let k: u8 = 2;
    println(n.gcd(k));
    let m: u64 = 12;
    let j: u8 = 4;
    println(m.gcd(j));
}
";
const EXPECTED: &str = "2
4
";
#[cfg(feature = "llvm")]
fn program() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-widen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, PROGRAM).unwrap();
    file
}
#[cfg(feature = "llvm")]
fn karac(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .output()
        .expect("karac");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}
#[test]
fn int_widen_interp() {
    let out = karac::mir::lower::run_source(PROGRAM)
        .unwrap_or_else(|e| panic!("{e}"))
        .output;
    assert_eq!(out, EXPECTED);
}
#[cfg(feature = "llvm")]
#[test]
fn int_widen_jit_and_aot() {
    let file = program();
    let f = file.to_str().unwrap();
    for mode in ["run", "__mir-llvm-run"] {
        let (ok, out) = karac(&[mode, f]);
        assert!(ok, "{mode}: {out}");
        assert_eq!(out, EXPECTED, "{mode}");
    }
    let dir = file.parent().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .args(["build", "main.kara"])
        .output()
        .expect("karac build");
    let (ok, out) = (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    assert!(ok, "{out}");
    let out = Command::new(dir.join("main")).output().expect("aot exe");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), EXPECTED);
    let _ = std::fs::remove_dir_all(dir);
}
