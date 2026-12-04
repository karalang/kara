//! `F16` and `Bf16` sort by IEEE totalOrder on every backend, as `F64` and
//! `F32` do (design.md § F32 and F64): `-0.0` before `0.0`, every NaN after
//! `+inf`, and inside a tuple too. The backend holds `f16` and `bf16` as
//! their `i16` bits, and the total-order key that B-2026-12-03-17 added
//! loaded them as floats, so a compiled `Vec[F16].sort()` panicked in the
//! compiler (key.rs `total_order_bits`). Pinned on the interpreter, the JIT
//! and builds at -O0 and -O2, with the zeros, infinities and NaNs read
//! through `hs[z]` so nothing folds.

use std::path::PathBuf;
use std::process::Command;

fn karac() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_karac"));
    cmd.env_remove("KARAC_OPT_LEVEL");
    cmd
}

fn fixture(tag: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "karac-half-total-order-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.kara");
    std::fs::write(&path, PROGRAM).unwrap();
    (dir, path)
}

const PROGRAM: &str = r#"import std.cmp.{F16, Bf16};
fn main() {
    let z = env.args().len() - 1;
    let hs: Vec[f16] = [3.0, -0.0, 0.0, -2.5, 1.0];
    let inf: f16 = 1.0 / hs[z + 1] * -1.0;
    let nan: f16 = hs[z + 1] / hs[z + 2];
    let mut v: Vec[F16] = Vec.new();
    for h in hs.iter() { v.push(F16 { value: h }); }
    v.push(F16 { value: nan });
    v.push(F16 { value: -nan });
    v.push(F16 { value: inf });
    v.push(F16 { value: -inf });
    v.sort();
    let mut line = "";
    for x in v.iter() { line = f"{line} {x.value}"; }
    println(f"f16:{line}");
    let bs: Vec[bf16] = [7.0, 0.0, -0.0, -7.0, 0.5];
    let bnan: bf16 = bs[z + 1] / bs[z + 2];
    let mut w: Vec[Bf16] = Vec.new();
    for b in bs.iter() { w.push(Bf16 { value: b }); }
    w.push(Bf16 { value: bnan });
    w.push(Bf16 { value: -bnan });
    w.sort();
    let mut line2 = "";
    for x in w.iter() { line2 = f"{line2} {x.value}"; }
    println(f"bf16:{line2}");
    let mut t: Vec[(F16, i64)] = Vec.new();
    t.push((F16 { value: hs[z + 2] }, 1));
    t.push((F16 { value: hs[z + 1] }, 2));
    t.sort();
    println(f"tuple: {t[0].1} {t[1].1}");
}
"#;

/// totalOrder: `-inf`, the negatives, `-0.0`, `0.0`, the positives, `+inf`,
/// and the NaNs (both canonicalized, so the negative one sorts last too).
const WANT: &str = "f16: -inf -2.5 -0.0 0.0 1.0 3.0 inf NaN NaN
bf16: -7.0 -0.0 0.0 0.5 7.0 NaN NaN
tuple: 2 1
";

#[test]
fn half_float_wrappers_sort_by_total_order_on_the_interpreter() {
    let (dir, path) = fixture("interp");
    let run = karac().arg("__mir-run").arg(&path).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), WANT);
}

#[cfg(feature = "llvm")]
#[test]
fn half_float_wrappers_sort_by_total_order_built_at_o0_and_o2() {
    for level in ["-O0", "-O2"] {
        let (dir, path) = fixture(&format!("build{level}"));
        let exe = dir.join("p");
        let build = karac()
            .args(["build", level])
            .arg(&path)
            .arg("-o")
            .arg(&exe)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{level}: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(&exe).output().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(String::from_utf8_lossy(&run.stdout), WANT, "{level}");
    }
}

#[cfg(feature = "llvm")]
#[test]
fn half_float_wrappers_sort_by_total_order_on_the_jit() {
    let (dir, path) = fixture("jit");
    let run = karac().arg("__mir-llvm-run").arg(&path).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(String::from_utf8_lossy(&run.stdout), WANT);
}
