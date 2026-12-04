//! Compile-time scaling on long but plain programs, from the probe's scaling
//! fuzzer (gen13.py / run13.py at 8674cb1501).
//!
//! - B-2026-12-03-84: a 2054-term `a + a + …` or an 848-call method chain
//!   overflowed the typechecker's stack, because the 128-level nesting limit
//!   counted nesting only. An expression is now at most 1024 levels deep,
//!   each operator or call in a chain counting one, and a deeper one is
//!   refused with a diagnostic.
//! - B-2026-12-03-83: about 684 chained untyped `let` statements were
//!   refused with "could not work out a type", because a long acyclic chain
//!   of type variables reached the 2048 resolve-depth limit that guarded
//!   against cycles.
//! - B-2026-12-03-88: a long function of branchy arithmetic; its program is
//!   pinned here for its answer, and the build-time measurements are in the
//!   row.

use std::process::Command;

fn karac(name: &str, cmd: &str, src: &str) -> (Option<i32>, String) {
    let dir = std::env::temp_dir().join(format!(
        "karac-compile-scaling-{name}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.kara");
    std::fs::write(&path, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(cmd)
        .arg(&path)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr),
    )
}

/// `let a = 1; println(a + a + … + a)` with `n` terms.
fn sum_of(n: usize) -> String {
    format!(
        "fn main() {{\n    let a = 1;\n    println({});\n}}\n",
        vec!["a"; n].join(" + ")
    )
}

/// `" x "` through `n` rounds of `.to_string().trim()`, then `.to_string()`.
fn trim_chain(n: usize) -> String {
    format!(
        "fn main() {{\n    let s = \" x \"{}.to_string();\n    println(s);\n}}\n",
        ".to_string().trim()".repeat(n)
    )
}

#[test]
fn scaling_a_sum_of_600_terms_runs() {
    let (code, out) = karac("sum600", "__mir-run", &sum_of(600));
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(out, "600\n");
}

#[test]
fn scaling_a_sum_of_2054_terms_is_refused_not_a_stack_overflow() {
    for n in [2054, 20000] {
        let (code, out) = karac(&format!("sum{n}"), "check", &sum_of(n));
        assert_eq!(code, Some(1), "n = {n}: {out}");
        assert!(out.contains("error[E0001]"), "n = {n}: {out}");
        assert!(
            out.contains("expression too deep: an expression may be at most 1024 levels deep"),
            "n = {n}: {out}"
        );
    }
}

#[test]
fn scaling_a_chain_of_400_method_calls_runs() {
    let (code, out) = karac("chain400", "__mir-run", &trim_chain(200));
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(out, "x\n");
}

#[test]
fn scaling_a_chain_of_2000_method_calls_is_refused_not_a_stack_overflow() {
    let (code, out) = karac("chain2000", "check", &trim_chain(1000));
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("expression too deep"), "{out}");
    assert!(out.contains("split it with `let` bindings"), "{out}");
}

/// `n` untyped `let`s, each the previous one's `(x * 3 + i) % 1000003`, and
/// the value the last one holds.
fn untyped_chain(n: usize) -> (String, i64) {
    let mut src = String::from("fn main() {\n    let mut x0 = 1;\n");
    let mut x: i64 = 1;
    for i in 1..n {
        src.push_str(&format!(
            "    let x{i} = (x{} * 3 + {i}) % 1000003;\n",
            i - 1
        ));
        x = (x * 3 + i as i64) % 1000003;
    }
    src.push_str(&format!("    println(x{});\n}}\n", n - 1));
    (src, x)
}

#[test]
fn scaling_684_untyped_lets_in_a_chain_check_and_run() {
    let (src, want) = untyped_chain(684);
    let (code, out) = karac("untyped684", "__mir-run", &src);
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(out, format!("{want}\n"));
}

#[test]
fn scaling_2000_untyped_lets_in_a_chain_check() {
    let (src, _) = untyped_chain(2000);
    let (code, out) = karac("untyped2000", "check", &src);
    assert_eq!(code, Some(0), "{out}");
    assert!(!out.contains("could not work out a type"), "{out}");
}

/// `n` statements of `if a + i > j { s = (s * 7 + i) % 1000003; } else { s
/// += 1; }` over `a = env.args().len()`, which is 1 here.
fn branchy(n: usize) -> (String, i64) {
    let mut src = String::from(
        "fn main() {\n    let mut s: i64 = 0;\n    let a = env.args().len() as i64;\n",
    );
    let (a, mut s): (i64, i64) = (1, 0);
    for i in 0..n as i64 {
        let j = if i % 8 == 7 { 0 } else { i % 7 };
        src.push_str(&format!(
            "    if a + {i} > {j} {{ s = (s * 7 + {i}) % 1000003; }} else {{ s += 1; }}\n"
        ));
        if a + i > j {
            s = (s * 7 + i) % 1000003;
        } else {
            s += 1;
        }
    }
    src.push_str("    println(s);\n}\n");
    (src, s)
}

#[test]
fn scaling_400_branchy_statements_run() {
    let (src, want) = branchy(400);
    let (code, out) = karac("branchy400", "__mir-run", &src);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.ends_with(&format!("{want}\n")), "{out}");
}
