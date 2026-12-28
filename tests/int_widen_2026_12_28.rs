//! B-2026-12-28-1: lossless integer method peers on interp, JIT and AOT.
use std::path::PathBuf;
use std::process::Command;

const PROGRAM: &str = r#"fn main() {
    let n: i64 = 10;
    let k: u8 = 2;
    println(n.gcd(k));
    println(n.checked_add(k));
    println(n.abs_diff(k));
    println(n.ilog(k));
    println(n.clamp(k, k));
    println(n.partial_cmp(k).is_some());
    println(n.div_euclid(k));
    println(n.div_ceil(k));

    let m: u64 = 12;
    let j: u8 = 4;
    println(m.gcd(j));

    let s: i8 = -2;
    println(n.checked_add(s));
    println(n.gcd(s));
    let high: u32 = 4294967295;
    println(n.checked_add(high));
    println(n.gcd(high));

    let xs: Vec[i32] = [2];
    for r in xs.iter() {
        println(n.gcd(r));
    }
    let si: isize = 10;
    let ui: usize = 10;
    println(si.gcd(k));
    println(ui.gcd(k));
}
"#;
const EXPECTED: &str =
    "2\nSome(12)\n8\n3\n2\ntrue\n5\n5\n4\nSome(8)\n2\nSome(4294967305)\n5\n2\n2\n2\n";

fn program(tag: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-widen-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, source).unwrap();
    file
}

#[test]
fn int_widen_interp() {
    let out = karac::mir::lower::run_source(PROGRAM)
        .unwrap_or_else(|e| panic!("{e}"))
        .output;
    assert_eq!(out, EXPECTED);
}

#[test]
fn int_widen_rejects_non_lossless() {
    for (tag, source) in [
        (
            "narrow",
            "fn main() { let n: u8 = 10; let k: u128 = 2; println(n.gcd(k)); }",
        ),
        (
            "signed-unsigned",
            "fn main() { let n: u64 = 10; let k: i8 = -2; println(n.gcd(k)); }",
        ),
        (
            "same-width-sign",
            "fn main() { let n: i64 = 10; let k: u64 = 2; println(n.gcd(k)); }",
        ),
    ] {
        let file = program(tag, source);
        let out = Command::new(env!("CARGO_BIN_EXE_karac"))
            .arg("check")
            .arg(&file)
            .output()
            .expect("karac check");
        assert!(
            !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("E0200"),
            "{tag}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

#[cfg(feature = "llvm")]
#[test]
fn int_widen_jit_and_aot() {
    let file = program("native", PROGRAM);
    for mode in ["__mir-run", "run", "__mir-llvm-run"] {
        let out = Command::new(env!("CARGO_BIN_EXE_karac"))
            .arg(mode)
            .arg(&file)
            .output()
            .expect("karac");
        assert!(
            out.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), EXPECTED, "{mode}");
    }
    let dir = file.parent().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .args(["build", "main.kara"])
        .output()
        .expect("karac build");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let executable = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
    let out = Command::new(executable).output().expect("aot exe");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), EXPECTED);
    let _ = std::fs::remove_dir_all(dir);
}
