//! Native, depth-bounded direct-forwarder pruning. The same program is compiled
//! with and without the experiment, checking both emitted bodies and run
//! behavior.

use super::{common, Scratch};
use std::fmt::Write;
use std::path::Path;
use std::process::{Command, Output};

fn program(leaf: &str, main: &str) -> String {
    program_depth(16, leaf, main)
}

fn program_depth(depth: usize, leaf: &str, main: &str) -> String {
    let mut src = leaf.to_owned();
    for i in 1..depth {
        let prev = i - 1;
        writeln!(src, "fn step{i}[T: Clone](x: T) -> T {{ step{prev}(x) }}").unwrap();
    }
    writeln!(src, "fn main() {{ {main} }}").unwrap();
    src
}

fn build(dir: &Path, enabled: bool, opt: &str, debug: &str) -> Output {
    build_mode(dir, Some(if enabled { "1" } else { "0" }), opt, debug)
}

fn build_mode(dir: &Path, flag: Option<&str>, opt: &str, debug: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_karac"));
    command
        .current_dir(dir)
        .env("KARAC_AUTO_PAR", "0")
        .env("KARAC_MIR_LL", dir.join("main.ll"))
        .env("KARAC_MIR_OPT", opt)
        .env("KARAC_DEBUG_INFO", debug)
        .env_remove("KARAC_MIR_AOT_DIRECT_FORWARDERS")
        .args(["build", "main.kara", "--release", "-o", "main.out"]);
    if let Some(flag) = flag {
        command.env("KARAC_MIR_AOT_DIRECT_FORWARDERS", flag);
    }
    command.output().unwrap()
}

fn has_body(dir: &Path, name: &str) -> bool {
    std::fs::read_to_string(dir.join("main.ll"))
        .unwrap()
        .lines()
        .any(|line| line.starts_with("define") && line.contains(name))
}

fn run(dir: &Path) -> (Option<i32>, Vec<u8>, Vec<u8>) {
    let out = Command::new(dir.join("main.out"))
        .current_dir(dir)
        .output()
        .unwrap();
    (out.status.code(), out.stdout, out.stderr)
}

#[test]
fn direct_forwarders_prune_generic_bodies_without_blocking_hot_inlining() {
    let scratch = Scratch::new();
    let dir = scratch.path();
    std::fs::write(
        dir.join("main.kara"),
        program(
            "fn step0[T: Clone](x: T) -> T { x.clone() }\n",
            "println(step15(42)); println(step15(\"hello\".to_string())); println(step15(2.5)); let mut s = 0; for i in 0..(8 + env.args().len()) { s += step15(i); } println(s);",
        ),
    )
    .unwrap();
    let baseline = build(dir, false, "2", "0");
    let Some(()) = common::build_or_skip(&baseline) else {
        return;
    };
    for ty in ["i64", "String", "f64"] {
        assert!(has_body(dir, &format!("step15[{ty}]")));
    }
    let expected = run(dir);
    assert_eq!(
        expected,
        (Some(0), b"42\nhello\n2.5\n36\n".to_vec(), Vec::new())
    );
    let candidate = build(dir, true, "2", "0");
    common::build_or_skip(&candidate).expect("same runtime as the baseline");
    for ty in ["i64", "String", "f64"] {
        assert!(!has_body(dir, &format!("step15[{ty}]")));
        assert!(has_body(dir, &format!("step0[{ty}]")));
    }
    assert_eq!(run(dir), expected);
    for (opt, debug) in [("0", "0"), ("2", "1")] {
        let off = build(dir, true, opt, debug);
        common::build_or_skip(&off).expect("same runtime as the baseline");
        assert!(has_body(dir, "step15[i64]"));
        assert_eq!(run(dir), expected);
    }
}

#[test]
fn direct_forwarders_keep_tracked_leafs_call_site() {
    let scratch = Scratch::new();
    let dir = scratch.path();
    std::fs::write(
        dir.join("main.kara"),
        program(
            "#[track_caller]\nfn step0[T: Clone](x: T) -> T { if env.args().len() > 0 { panic(\"tracked\"); } x.clone() }\n",
            "println(step15(42));",
        ),
    )
    .unwrap();
    let baseline = build(dir, false, "2", "0");
    let Some(()) = common::build_or_skip(&baseline) else {
        return;
    };
    let expected = run(dir);
    assert_eq!(expected.0, Some(101));
    assert!(String::from_utf8_lossy(&expected.2).contains("tracked"));
    let candidate = build(dir, true, "2", "0");
    common::build_or_skip(&candidate).expect("same runtime as the baseline");
    assert!(has_body(dir, "step1[i64]"));
    assert_eq!(run(dir), expected);
}

#[test]
fn direct_forwarders_do_not_bypass_explicit_codegen_hints() {
    let scratch = Scratch::new();
    let dir = scratch.path();
    let source = program(
        "fn step0[T: Clone](x: T) -> T { x.clone() }\n",
        "println(step15(42));",
    )
    .replace("fn step1[T:", "#[inline(never)]\nfn step1[T:");
    std::fs::write(dir.join("main.kara"), source).unwrap();
    let baseline = build(dir, false, "2", "0");
    let Some(()) = common::build_or_skip(&baseline) else {
        return;
    };
    let expected = run(dir);
    assert_eq!(expected, (Some(0), b"42\n".to_vec(), Vec::new()));
    let candidate = build(dir, true, "2", "0");
    common::build_or_skip(&candidate).expect("same runtime as the baseline");
    assert!(
        has_body(dir, "step1[i64]"),
        "explicit hint body was bypassed"
    );
    assert!(!has_body(dir, "step15[i64]"), "unhinted wrappers remain");
    assert_eq!(run(dir), expected);
}

#[test]
fn direct_forwarders_keep_cycles_and_effectful_bodies() {
    let scratch = Scratch::new();
    let dir = scratch.path();
    let cases = [
        (
            "fn first[T: Clone](x: T) -> T { second(x) } fn second[T: Clone](x: T) -> T { first(x) } fn outer[T: Clone](x: T) -> T { first(x) } fn main() { if env.args().len() > 1 { println(outer(42)); } }",
            "outer[i64]",
            b"".as_slice(),
        ),
        (
            "fn leaf[T: Clone](x: T) -> T { x.clone() } fn middle[T: Clone](x: T) -> T { println(7); leaf(x) } fn outer[T: Clone](x: T) -> T { middle(x) } fn main() { println(outer(42)); }",
            "middle[i64]",
            b"7\n42\n".as_slice(),
        ),
    ];
    for (source, keep, output) in cases {
        std::fs::write(dir.join("main.kara"), source).unwrap();
        let baseline = build(dir, false, "2", "0");
        let Some(()) = common::build_or_skip(&baseline) else {
            return;
        };
        let expected = run(dir);
        assert_eq!(expected.0, Some(0));
        assert_eq!(expected.1, output);
        let candidate = build(dir, true, "2", "0");
        common::build_or_skip(&candidate).expect("same runtime as the baseline");
        assert!(has_body(dir, keep));
        assert_eq!(run(dir), expected);
    }
}

#[test]
fn direct_forwarders_default_only_collapses_deep_chains() {
    let scratch = Scratch::new();
    let dir = scratch.path();
    for depth in [16, 48] {
        let root = depth - 1;
        std::fs::write(
            dir.join("main.kara"),
            program_depth(
                depth,
                "fn step0[T: Clone](x: T) -> T { x.clone() }\n",
                &format!("println(step{root}(42));"),
            ),
        )
        .unwrap();
        let baseline = build(dir, false, "2", "0");
        let Some(()) = common::build_or_skip(&baseline) else {
            return;
        };
        assert!(has_body(dir, &format!("step{root}[i64]")));
        let expected = run(dir);
        assert_eq!(expected.0, Some(0));
        assert_eq!(expected.1, b"42\n");
        let default = build_mode(dir, None, "2", "0");
        common::build_or_skip(&default).expect("same runtime as baseline");
        assert_eq!(has_body(dir, &format!("step{root}[i64]")), depth == 16);
        assert_eq!(run(dir), expected);
    }
}

#[test]
fn direct_forwarders_preserve_indirect_function_values() {
    let scratch = Scratch::new();
    let dir = scratch.path();
    std::fs::write(
        dir.join("main.kara"),
        program_depth(
            48,
            "fn step0[T: Clone](x: T) -> T { x.clone() }\nfn other(x: i64) -> i64 { x + 1 }\n",
            "let fs: Vec[Fn(i64) -> i64] = [step47, other]; let i = env.args().len() - 1; println(fs[i](7)); println(step47(42));",
        ),
    )
    .unwrap();
    let baseline = build_mode(dir, Some("0"), "2", "0");
    let Some(()) = common::build_or_skip(&baseline) else {
        return;
    };
    let expected = run(dir);
    assert_eq!(expected, (Some(0), b"7\n42\n".to_vec(), Vec::new()));
    let run_other = || {
        let out = Command::new(dir.join("main.out"))
            .current_dir(dir)
            .arg("other")
            .output()
            .unwrap();
        (out.status.code(), out.stdout, out.stderr)
    };
    let other = run_other();
    assert_eq!(other, (Some(0), b"8\n42\n".to_vec(), Vec::new()));
    let candidate = build_mode(dir, None, "2", "0");
    common::build_or_skip(&candidate).expect("same runtime as the baseline");
    assert!(
        has_body(dir, "step47[i64]"),
        "address-taken body is retained"
    );
    assert!(!has_body(dir, "step46[i64]"), "direct suffix is pruned");
    assert_eq!(run(dir), expected);
    assert_eq!(run_other(), other);
}
