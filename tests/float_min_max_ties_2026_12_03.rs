//! B-2026-12-03-27 (library/core-types.md, `min`, `max` and `clamp`):
//! `x.max(y)` and `x.min(y)` on `f64` and `f32` return `self` on a tie,
//! `0.0` against `-0.0` included, and the other operand when `self` is NaN,
//! on every backend and at every optimization level. The interpreter used
//! Rust's `f64::max`, which returned the second argument on the zero pair;
//! the compiled lanes lowered to `llvm.maxnum` / `llvm.minnum`, which
//! answered the first at -O0 and `0.0` both ways at -O2, and folded a
//! literal pair differently from the same pair at runtime. Pinned with both
//! orders, f64 and f32, a literal pair and a runtime pair (read through
//! `src[z]`, so nothing folds), on the interpreter and built at -O0 and -O2.

use std::path::PathBuf;
use std::process::Command;

fn karac() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_karac"));
    cmd.env_remove("KARAC_OPT_LEVEL");
    cmd
}

fn fixture(tag: &str) -> (PathBuf, PathBuf) {
    let dir =
        std::env::temp_dir().join(format!("karac-float-min-max-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.kara");
    std::fs::write(&path, PROGRAM).unwrap();
    (dir, path)
}

const PROGRAM: &str = r#"fn main() {
    let z = env.args().len() - 1;
    let src: Vec[f64] = [0.0, -0.0, f64.NAN, 1.5];
    let p = src[z];
    let n = src[z + 1];
    let nan = src[z + 2];
    let x = src[z + 3];
    println(f"f64 runtime: {p.max(n)} {n.max(p)} {p.min(n)} {n.min(p)}");
    println(f"f64 literal: {0.0.max(-0.0)} {(-0.0).max(0.0)} {0.0.min(-0.0)} {(-0.0).min(0.0)}");
    println(f"f64 nan: {nan.max(x)} {x.max(nan)} {nan.min(x)} {x.min(nan)}");
    println(f"f64 nan literal: {f64.NAN.max(1.5)} {1.5.max(f64.NAN)} {f64.NAN.min(1.5)} {1.5.min(f64.NAN)}");
    let (q, m, fnan, y) = (p as f32, n as f32, nan as f32, x as f32);
    println(f"f32 runtime: {q.max(m)} {m.max(q)} {q.min(m)} {m.min(q)}");
    let (a, b): (f32, f32) = (0.0, -0.0);
    println(f"f32 literal: {a.max(b)} {b.max(a)} {a.min(b)} {b.min(a)}");
    println(f"f32 nan: {fnan.max(y)} {y.max(fnan)} {fnan.min(y)} {y.min(fnan)}");
    println(f"ordered: {p.max(x)} {x.max(p)} {p.min(x)} {x.min(p)}");
    println(f"free: {max(p, n)} {max(n, p)} {min(p, n)} {min(n, p)} {max(-0.0, 0.0)} {min(0.0, -0.0)}");
}
"#;

/// From the spec: a tie keeps `self` (the free function its first
/// argument), a NaN `self` yields the other operand.
const WANT: &str = "f64 runtime: 0.0 -0.0 0.0 -0.0
f64 literal: 0.0 -0.0 0.0 -0.0
f64 nan: 1.5 1.5 1.5 1.5
f64 nan literal: 1.5 1.5 1.5 1.5
f32 runtime: 0.0 -0.0 0.0 -0.0
f32 literal: 0.0 -0.0 0.0 -0.0
f32 nan: 1.5 1.5 1.5 1.5
ordered: 1.5 1.5 0.0 0.0
free: 0.0 -0.0 0.0 -0.0 -0.0 0.0
";

#[test]
fn float_min_max_tie_keeps_self_on_the_interpreter() {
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
fn float_min_max_tie_keeps_self_built_at_o0_and_o2() {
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
fn float_min_max_tie_keeps_self_on_the_jit() {
    let (dir, path) = fixture("jit");
    let run = karac().arg("__mir-llvm-run").arg(&path).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(String::from_utf8_lossy(&run.stdout), WANT);
}
