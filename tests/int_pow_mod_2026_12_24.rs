//! B-2026-12-24-11: `pow_mod()` on integers, interp + JIT + AOT.
use std::path::PathBuf;
use std::process::Command;
const PROGRAM: &str = "fn main() {
    println((2).pow_mod(10, 1000));
    println((-2).pow_mod(3, 5));
    println((5).pow_mod(0, 7));
    println((123456789).pow_mod(100000, 1000000007));
}
";
const EXPECTED: &str = "24
2
1
664774002
";
fn program() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-bit-length-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, PROGRAM).unwrap();
    file
}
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
fn int_pow_mod_interp() {
    let out = karac::mir::lower::run_source(PROGRAM)
        .unwrap_or_else(|e| panic!("{e}"))
        .output;
    assert_eq!(out, EXPECTED);
}
#[cfg(feature = "llvm")]
#[test]
fn int_pow_mod_jit_and_aot() {
    let file = program();
    let f = file.to_str().unwrap();
    let (ok, out) = karac(&["run", f]);
    assert!(ok, "{out}");
    assert_eq!(out, EXPECTED);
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
}
