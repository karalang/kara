//! Exercise the native opt-in through `karac build`; use a small budget
//! so the test does not have to compile the 1,600-deep performance fixture.

use super::{common, Scratch};
use std::fmt::Write;
use std::path::Path;
use std::process::{Command, Output};

const BUDGET: &str = "KARAC_MIR_AOT_COLD_INLINE_BUDGET";
const PHASE: &str = "[mir-time] cold inline budget, ";

fn program(leaf: &str, main: &str) -> String {
    let mut src = format!("fn step0(x: i64) -> i64 {{ {leaf} }}\n");
    for i in 1..64 {
        let prev = i - 1;
        writeln!(src, "fn step{i}(x: i64) -> i64 {{ step{prev}(x) }}").unwrap();
    }
    writeln!(src, "fn main() {{ {main} }}").unwrap();
    src
}

fn build(dir: &Path, budget: Option<&str>, extra: &[&str], opt: &str, debug: &str) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_karac"));
    cmd.current_dir(dir)
        .env_remove(BUDGET)
        .env("KARAC_MIR_TIME", "1")
        .env("KARAC_AUTO_PAR", "0")
        .env("KARAC_MIR_OPT", opt)
        .env("KARAC_DEBUG_INFO", debug)
        .args(["build", "main.kara", "--release", "-o", "main.out"])
        .args(extra);
    if let Some(n) = budget {
        cmd.env(BUDGET, n);
    }
    cmd.output().unwrap()
}

fn kept(build: &Output) -> Option<usize> {
    String::from_utf8_lossy(&build.stderr)
        .lines()
        .find_map(|line| {
            let n = line.strip_prefix(PHASE)?.split_once(" kept out")?.0;
            Some(n.parse().unwrap())
        })
}

fn run(dir: &Path) -> (Option<i32>, Vec<u8>, Vec<u8>) {
    let out = Command::new(dir.join("main.out"))
        .current_dir(dir)
        .env("KARAC_THREADS", "1")
        .output()
        .unwrap();
    (out.status.code(), out.stdout, out.stderr)
}

#[test]
fn cold_budget_applies_to_startup_but_not_a_hot_call_or_disabled_build() {
    let scratch = Scratch::new();
    let dir = scratch.path();
    for (main, want, cold) in [
        (
            "println(step63(env.args().len()));",
            b"13\n".as_slice(),
            true,
        ),
        (
            "let mut sum = 0; for i in 0..(8 + env.args().len()) { sum = sum + step63(i); } println(sum);",
            b"144\n".as_slice(),
            false,
        ),
    ] {
        std::fs::write(dir.join("main.kara"), program("x + 12", main)).unwrap();
        let off = build(dir, None, &[], "2", "0");
        let Some(()) = common::build_or_skip(&off) else {
            return;
        };
        assert_eq!(kept(&off), None);
        let original = std::fs::read(dir.join("main.out")).unwrap();
        let on = build(dir, Some("200"), &[], "2", "0");
        common::build_or_skip(&on).expect("same runtime as the baseline");
        assert_eq!(kept(&on).expect("eligible native build") > 0, cold);
        assert_eq!(run(dir), (Some(0), want.to_vec(), Vec::new()));
        if !cold && cfg!(target_os = "linux") {
            assert!(
                original == std::fs::read(dir.join("main.out")).unwrap(),
                "hot code changed"
            );
        }
        let zero = build(dir, Some("0"), &[], "2", "0");
        common::build_or_skip(&zero).expect("same runtime as the baseline");
        assert_eq!(kept(&zero), None);
        assert_eq!(run(dir), (Some(0), want.to_vec(), Vec::new()));
        if cold {
            for (budget, expected) in [("1000000", Some(0)), ("bad", None)] {
                let built = build(dir, Some(budget), &[], "2", "0");
                common::build_or_skip(&built).expect("same runtime as the baseline");
                assert_eq!(kept(&built), expected);
                assert_eq!(run(dir), (Some(0), want.to_vec(), Vec::new()));
            }
        }
    }
}

#[test]
fn cold_budget_keeps_the_original_panic_diagnostic() {
    let scratch = Scratch::new();
    let dir = scratch.path();
    let src = program("12 / x", "println(step63(env.args().len() - 1));");
    std::fs::write(dir.join("main.kara"), src).unwrap();
    let off = build(dir, None, &[], "2", "0");
    let Some(()) = common::build_or_skip(&off) else {
        return;
    };
    let expected = run(dir);
    let stderr = String::from_utf8_lossy(&expected.2);
    assert_eq!(expected.0, Some(101));
    assert!(
        stderr.contains("main.kara:1:27") && stderr.contains("division by zero"),
        "{stderr}"
    );
    let on = build(dir, Some("200"), &[], "2", "0");
    common::build_or_skip(&on).expect("same runtime as the baseline");
    assert!(kept(&on).unwrap() > 0);
    assert_eq!(run(dir), expected);
}

#[test]
fn cold_budget_skips_unoptimized_debug_and_hotswap_builds() {
    let scratch = Scratch::new();
    let dir = scratch.path();
    let src = program(
        "x + 12",
        "println(step63(env.args().len()) + exported_value(2));",
    ) + "\npub fn exported_value(x: i64) -> i64 { x }\n";
    std::fs::write(dir.join("main.kara"), src).unwrap();
    for (flags, opt, debug) in [
        (&[][..], "0", "0"),
        (&[][..], "2", "1"),
        (&["--enable-hot-swap"][..], "2", "0"),
    ] {
        let built = build(dir, Some("200"), flags, opt, debug);
        let Some(()) = common::build_or_skip(&built) else {
            return;
        };
        assert_eq!(kept(&built), None, "{flags:?} at -O{opt}, debug={debug}");
        assert_eq!(run(dir), (Some(0), b"15\n".to_vec(), Vec::new()));
    }
}
