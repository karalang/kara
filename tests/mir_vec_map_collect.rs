//! `v.iter().map(|x| ..).collect()` over a `Vec` into a `Vec`
//! (B-2026-12-02-216) lowers to the push loop it stands for, into a vector
//! presized to `v`'s length: the closure literal is called on a reference
//! to each element, so neither the library's `VecIter.map` nor
//! `IterMap.collect` runs. Through the library kata 1920's
//! `nums.iter().map(|x| nums[x]).collect()` cost about 15 instructions an
//! item against 10.5 for the push loop. The pins: a borrowed parameter
//! read inside the closure, an empty vector, owned and struct elements, a
//! closure that writes a captured variable, a capture with a `Drop` that
//! runs once at its scope's end, a nested map/collect, a `mut ref` source
//! written after the collect, and a vector of references, on the
//! interpreter, the built binary and ASan; and the built IR naming no
//! `map` or `collect` body.
#![cfg(feature = "llvm")]

mod common;

use std::process::Command;

const SRC: &str = r#"struct Noisy { n: i64 }
impl Drop for Noisy { fn drop(mut ref self) { println(f"drop {self.n}"); } }
struct P { name: String, age: i64 }

fn build_array(nums: Vec[i64]) -> Vec[i64] { nums.iter().map(|x| nums[x]).collect() }

fn doubled(v: mut ref Vec[i64]) -> Vec[i64] {
    let r: Vec[i64] = v.iter().map(|x| x * 2).collect();
    v.push(9);
    r
}

fn main() {
    println(f"{build_array([0, 2, 1, 5, 3, 4])}");
    let e: Vec[i64] = Vec.new();
    let r: Vec[i64] = e.iter().map(|x| x * 2).collect();
    println(f"{r.len()} {r.capacity() >= 0}");
    let ws = ["x".to_string(), "yz".to_string()];
    let up: Vec[String] = ws.iter().map(|w| w.to_uppercase()).collect();
    let lens: Vec[i64] = ws.iter().map(|w| w.len() as i64).collect();
    println(f"{up} {lens} {ws}");
    let ps = [P { name: "al".to_string(), age: 3 }, P { name: "bo".to_string(), age: 40 }];
    let names: Vec[String] = ps.iter().map(|p| p.name.clone()).collect();
    println(f"{names} {ps[1].age}");
    let mut c = 0;
    let run: Vec[i64] = [1, 2, 3, 4].iter().map(|x| { c += x; c }).collect();
    println(f"{run} {c}");
    let d = Noisy { n: 7 };
    let shifted: Vec[i64] = run.iter().map(|x| x + d.n).collect();
    println(f"{shifted}");
    let grid: Vec[Vec[i64]] = run.iter().map(|a| run.iter().map(|b| a * b).collect()).collect();
    println(f"{grid}");
    let mut v = [1, 2, 3];
    let dv = doubled(mut v);
    println(f"{dv} {v}");
    let a = 5;
    let b = 6;
    let refs = [ref a, ref b];
    let back: Vec[i64] = refs.iter().map(|r| *r + 1).collect();
    println(f"{back}");
}
"#;

const WANT: &str = "[0, 1, 2, 4, 5, 3]\n0 true\n[X, YZ] [1, 2] [x, yz]\n[al, bo] 40\n[1, 3, 6, 10] 10\n[8, 10, 13, 17]\n[[1, 3, 6, 10], [3, 9, 18, 30], [6, 18, 36, 60], [10, 30, 60, 100]]\n[2, 4, 6] [1, 2, 3, 9]\n[6, 7]\ndrop 7\n";

fn karac() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_karac"));
    c.env("KARAC_AUTO_PAR", "0");
    c
}

#[test]
fn mir_vec_map_collect_runs_the_closure_in_a_presized_push_loop() {
    let d = std::env::temp_dir().join(format!("karac-vec-map-collect-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let file = d.join("main.kara");
    std::fs::write(&file, SRC).unwrap();
    let file = file.to_str().unwrap();
    let interp = karac().args(["__mir-run", file]).output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&interp.stdout),
        WANT,
        "{}",
        String::from_utf8_lossy(&interp.stderr)
    );
    let exe = d.join("main");
    let ll = d.join("main.ll");
    let built = karac()
        .env("KARAC_MIR_LL", &ll)
        .args(["build", file, "-o", exe.to_str().unwrap()])
        .output()
        .unwrap();
    let why = String::from_utf8_lossy(&built.stderr).to_string();
    if common::link_or_skip(if built.status.success() {
        Ok(())
    } else {
        Err(why)
    })
    .is_none()
    {
        return;
    }
    let ran = Command::new(&exe).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&ran.stdout), WANT);
    let ir = std::fs::read_to_string(&ll).unwrap();
    for name in ["].map[", "].collect["] {
        assert!(
            !ir.lines()
                .any(|l| l.starts_with("define") && l.contains(name)),
            "the library's {name} is still emitted"
        );
    }
    if std::env::var_os("KARAC_SKIP_ASAN_TESTS").is_none() {
        let asan = karac().args(["__mir-llvm-asan", file]).output().unwrap();
        let err = String::from_utf8_lossy(&asan.stderr);
        // A stale archive or KARAC_REQUIRE_RUNTIME_ARCHIVE=1 fails here (B-2026-11-21-10).
        if !(asan.status.code() == Some(3)
            && err.contains("Linker failed")
            && common::link_or_skip(Err(err.to_string())).is_none())
        {
            assert!(asan.status.success(), "{err}");
            assert_eq!(String::from_utf8_lossy(&asan.stdout), WANT);
        }
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn mir_vec_map_chain_does_not_materialize_intermediate_adapters() {
    let d = std::env::temp_dir().join(format!("karac-vec-map-chain-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    let file = d.join("main.kara");
    let mut src = "fn main() { let v: Vec[i64] = [1, 2, 3]; let w: Vec[i64] = v.iter()".to_owned();
    src.push_str(&".map(|x| x + 1).map(|x| x - 1)".repeat(24));
    src.push_str(".collect(); println(w[2]); }");
    std::fs::write(&file, src).unwrap();
    let file = file.to_str().unwrap();
    let exe = d.join("main");
    let ll = d.join("main.ll");
    if !build_chain(file, &exe, &ll) {
        return;
    }
    let ran = Command::new(&exe).output().unwrap();
    assert!(ran.status.success());
    assert_eq!(ran.stdout, b"3\n");
    let ir = std::fs::read_to_string(&ll).unwrap();
    assert!(
        !ir.lines()
            .any(|l| l.starts_with("define") && (l.contains("].map[") || l.contains("IterMap"))),
        "an intermediate adapter is still emitted"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn mir_vec_map_chain_fuses_same_type_integer_widths() {
    use std::fmt::Write as _;

    let d = std::env::temp_dir().join(format!(
        "karac-vec-map-chain-integer-widths-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&d).unwrap();
    let file = d.join("main.kara");
    let widths = [
        "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize",
    ];
    let mut src = String::from("fn main() {\n");
    for (i, ty) in widths.iter().enumerate() {
        writeln!(
            src,
            "    let v{i}: Vec[{ty}] = [1, 2, 3];\n    let w{i}: Vec[{ty}] = v{i}.iter().map(|x| x + 1).map(|x| x * 3).collect();\n    println(w{i}[2]);"
        )
        .unwrap();
    }
    src.push_str("}\n");
    std::fs::write(&file, src).unwrap();
    let exe = d.join("main");
    let ll = d.join("main.ll");
    if !build_chain(file.to_str().unwrap(), &exe, &ll) {
        return;
    }
    let ran = Command::new(&exe).output().unwrap();
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    assert_eq!(ran.stdout, b"12\n".repeat(widths.len()));
    let ir = std::fs::read_to_string(&ll).unwrap();
    assert!(
        !ir.lines()
            .any(|l| l.starts_with("define") && l.contains("IterMap")),
        "an intermediate adapter is still emitted"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn mir_vec_map_chain_preserves_effect_order_and_fallback() {
    let d = std::env::temp_dir().join(format!(
        "karac-vec-map-chain-effects-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&d).unwrap();
    let file = d.join("main.kara");
    std::fs::write(
        &file,
        r#"struct Noisy { n: i64 }
impl Drop for Noisy { fn drop(mut ref self) { println(f"drop {self.n}"); } }

fn main() {
    let v: Vec[i64] = [2, 3];
    let effects: Vec[i64] = v.iter().map(|x| { println(f"a{x}"); x * 2 })
        .map(|x| { println(f"b{x}"); x + 1 }).collect();
    println(f"{effects}");
    let mut total = 0;
    let running: Vec[i64] = v.iter().map(|x| { total += x; total })
        .map(|x| x + 1).collect();
    println(f"{running} {total}");
    let owns: Vec[i64] = v.iter().map(|x| Noisy { n: x + 1 })
        .map(|t| t.n + 2).collect();
    println(f"{owns}");
}
"#,
    )
    .unwrap();
    let file = file.to_str().unwrap();
    let want = b"a2\nb4\na3\nb6\n[5, 7]\n[3, 6] 5\ndrop 3\ndrop 4\n[5, 6]\n";
    let interp = karac().args(["__mir-run", file]).output().unwrap();
    assert!(
        interp.status.success(),
        "{}",
        String::from_utf8_lossy(&interp.stderr)
    );
    assert_eq!(interp.stdout, want);
    let exe = d.join("main");
    let ll = d.join("main.ll");
    if !build_chain(file, &exe, &ll) {
        return;
    }
    let ran = Command::new(&exe).output().unwrap();
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    assert_eq!(ran.stdout, want);
    let ir = std::fs::read_to_string(&ll).unwrap();
    assert!(ir
        .lines()
        .any(|l| l.starts_with("define") && l.contains("IterMap")));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn mir_vec_map_chain_preserves_checked_overflow() {
    let d = std::env::temp_dir().join(format!(
        "karac-vec-map-chain-overflow-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&d).unwrap();
    let file = d.join("main.kara");
    std::fs::write(
        &file,
        r#"fn main() {
    let v: Vec[i64] = [9223372036854775807];
    let w: Vec[i64] = v.iter().map(|x| x + 1).map(|x| x - 1).collect();
    println(w[0]);
}
"#,
    )
    .unwrap();
    let exe = d.join("main");
    if !build_chain(file.to_str().unwrap(), &exe, &d.join("main.ll")) {
        return;
    }
    let ran = Command::new(&exe).output().unwrap();
    assert!(!ran.status.success());
    assert!(ran.stdout.is_empty());
    let err = String::from_utf8_lossy(&ran.stderr);
    assert!(err.contains("integer overflow"), "{err}");
    let _ = std::fs::remove_dir_all(&d);
}

fn build_chain(file: &str, exe: &std::path::Path, ll: &std::path::Path) -> bool {
    let built = karac()
        .env("KARAC_MIR_LL", ll)
        .args(["build", file, "-o", exe.to_str().unwrap()])
        .output()
        .unwrap();
    let why = String::from_utf8_lossy(&built.stderr).to_string();
    common::link_or_skip(if built.status.success() {
        Ok(())
    } else {
        Err(why)
    })
    .is_some()
}

#[test]
fn mir_vec_bound_map_chain_does_not_materialize_single_use_adapter() {
    let d = std::env::temp_dir().join(format!("karac-vec-bound-map-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    let file = d.join("main.kara");
    let mut src = "fn main() { let v: Vec[i64] = [1, 2, 3]; let chain = v.iter()".to_owned();
    src.push_str(&".map(|x| x + 1).map(|x| x - 1)".repeat(24));
    src.push_str("; let w: Vec[i64] = chain.collect(); println(w[2]); }");
    std::fs::write(&file, src).unwrap();
    let file = file.to_str().unwrap();
    for (n, auto) in ["0", "1"].into_iter().enumerate() {
        let exe = d.join(format!("main-{n}"));
        let ll = d.join(format!("main-{n}.ll"));
        let built = karac()
            .env("KARAC_AUTO_PAR", auto)
            .env("KARAC_MIR_LL", &ll)
            .args(["build", "--release", file, "-o", exe.to_str().unwrap()])
            .output()
            .unwrap();
        let result = if built.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&built.stderr).to_string())
        };
        if common::link_or_skip(result).is_none() {
            return;
        }
        let ran = Command::new(&exe).output().unwrap();
        assert!(ran.status.success());
        assert_eq!(ran.stdout, b"3\n");
        let ir = std::fs::read_to_string(&ll).unwrap();
        assert!(
            !ir.lines()
                .any(|l| l.starts_with("define") && l.contains("IterMap")),
            "an intermediate adapter is still emitted (auto-par={auto})"
        );
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn mir_vec_bound_map_chain_still_checks_iterator_ownership() {
    let d = std::env::temp_dir().join(format!("karac-vec-bound-map-errors-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    for (suffix, code, body) in [
        (
            "borrow",
            "E0516",
            "v.push(4); let out: Vec[i64] = chain.collect(); println(out.len());",
        ),
        (
            "move",
            "E0500",
            "let out: Vec[i64] = chain.collect(); let again: Vec[i64] = chain.collect(); println(out.len() + again.len());",
        ),
    ] {
        let file = d.join(format!("{suffix}.kara"));
        std::fs::write(
            &file,
            format!("fn main() {{ let mut v: Vec[i64] = [1, 2, 3]; let chain = v.iter().map(|x| x + 1).map(|x| x * 2); {body} }}"),
        )
        .unwrap();
        for mode in ["check", "build"] {
            let failed = karac().arg(mode).arg(&file).output().unwrap();
            assert!(!failed.status.success(), "{suffix}: {mode}");
            let stderr = String::from_utf8_lossy(&failed.stderr);
            assert!(stderr.contains(code), "{suffix}: {mode}: {stderr}");
        }
    }
    let _ = std::fs::remove_dir_all(&d);
}
