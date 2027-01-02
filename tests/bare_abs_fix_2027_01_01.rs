//! B-2026-12-31-2 (partial): bare `abs(x)` named the method spelling
//! `x.abs()` but `karac fix` offered no machine edit. The pure numeric
//! method-as-function spellings are a one-to-one rewrite, so they now
//! carry the edit; mutating/ambiguous names stay help-only.

#[path = "mend_support/mod.rs"]
mod mend_support;

use mend_support::{assert_refusal, assert_repair, assert_unchanged};

#[test]
fn bare_abs_is_repaired_to_method_call() {
    assert_repair(
        "bare-abs-i64",
        "fn main() {\n    println(abs(-7));\n}\n",
        &[("E0100", "is a method")],
        "fn main() {\n    println((-7).abs());\n}\n",
        Some("7\n"),
    );
    // Float receiver and another unary spelling.
    assert_repair(
        "bare-sqrt-f64",
        "fn main() {\n    println(sqrt(16.0));\n}\n",
        &[("E0100", "is a method")],
        "fn main() {\n    println((16.0).sqrt());\n}\n",
        Some("4.0\n"),
    );
}

#[test]
fn bare_pow_moves_receiver() {
    assert_repair(
        "bare-pow",
        "fn main() {\n    println(pow(3, 2));\n}\n",
        &[("E0100", "is a method")],
        "fn main() {\n    println((3).pow(2));\n}\n",
        Some("9\n"),
    );
}

#[test]
fn wrong_arity_and_mutating_names_stay_help_only() {
    // abs with two arguments is not the method spelling; no edit.
    assert_refusal(
        "bare-abs-two-args",
        "fn main() {\n    let x: i64 = -7;\n    println(abs(x, 1));\n}\n",
        &[("E0100", "is a method")],
    );
    // Name+arity alone does not prove a numeric receiver.
    assert_refusal(
        "bare-abs-identifier-unproven",
        "fn main() {\n    let x: i64 = -7;\n    println(abs(x));\n}\n",
        &[("E0100", "is a method")],
    );
    assert_refusal(
        "bare-abs-string",
        "fn main() { println(abs(\"s\")); }\n",
        &[("E0100", "is a method")],
    );
    assert_refusal(
        "bare-sqrt-integer-literal",
        "fn main() { println(sqrt(16)); }\n",
        &[("E0100", "is a method")],
    );
    // sort mutates its receiver; rewriting could drop the result the
    // author expected, so it stays a diagnostic without an edit.
    assert_refusal(
        "bare-sort-help-only",
        "fn main() {\n    let mut xs: Vec[i64] = [2, 1];\n    sort(xs);\n    println(xs);\n}\n",
        &[("E0100", "is a method")],
    );
}

#[test]
fn suffixed_and_binary_spellings_are_repaired() {
    assert_repair(
        "bare-abs-i32-suffix",
        "fn main() {\n    println(abs(-7i32));\n}\n",
        &[("E0100", "is a method")],
        "fn main() {\n    println((-7i32).abs());\n}\n",
        Some("7\n"),
    );
    // Unsigned receivers have `pow` (unlike `abs`).
    assert_repair(
        "bare-pow-u64",
        "fn main() {\n    println(pow(3u64, 2));\n}\n",
        &[("E0100", "is a method")],
        "fn main() {\n    println((3u64).pow(2));\n}\n",
        Some("9\n"),
    );
    assert_repair(
        "bare-pow-float",
        "fn main() {\n    println(pow(2.0, 3.0));\n}\n",
        &[("E0100", "is a method")],
        "fn main() {\n    println((2.0).pow(3.0));\n}\n",
        Some("8.0\n"),
    );
    assert_repair(
        "bare-powi-negative-exponent",
        "fn main() {\n    println(powi(2.0, -2));\n}\n",
        &[("E0100", "is a method")],
        "fn main() {\n    println((2.0).powi(-2));\n}\n",
        Some("0.25\n"),
    );
    // Rust's `powf` renames to Kāra's `pow` as it moves.
    assert_repair(
        "bare-powf-renames-to-pow",
        "fn main() {\n    println(powf(2.0, 3.0));\n}\n",
        &[("E0100", "is a method")],
        "fn main() {\n    println((2.0).pow(3.0));\n}\n",
        Some("8.0\n"),
    );
}

#[test]
fn unproven_suffix_exponent_and_comment_spans_stay_help_only() {
    // No `abs` on unsigned integers: the suffix is part of the proof.
    assert_refusal(
        "bare-abs-u64-suffix",
        "fn main() { println(abs(7u64)); }\n",
        &[("E0100", "is a method")],
    );
    assert_refusal(
        "bare-abs-usize-suffix",
        "fn main() { println(abs(7usize)); }\n",
        &[("E0100", "is a method")],
    );
    // The exponent must be proven too, not just the receiver.
    assert_refusal(
        "bare-pow-string-exponent",
        "fn main() { println(pow(3, \"bad\")); }\n",
        &[("E0100", "is a method")],
    );
    assert_refusal(
        "bare-powi-string-exponent",
        "fn main() { println(powi(2.0, \"bad\")); }\n",
        &[("E0100", "is a method")],
    );
    assert_refusal(
        "bare-pow-negative-exponent",
        "fn main() { println(pow(3, -1)); }\n",
        &[("E0100", "is a method")],
    );
    assert_refusal(
        "bare-pow-float-exponent-on-int",
        "fn main() { println(pow(3, 2.0)); }\n",
        &[("E0100", "is a method")],
    );
    // A comment inside a replaced span would be deleted by the edit.
    assert_refusal(
        "bare-abs-comment-before-receiver",
        "fn main() { println(abs(/* keep */ -7)); }\n",
        &[("E0100", "is a method")],
    );
    assert_refusal(
        "bare-pow-comment-before-exponent",
        "fn main() { println(pow(3, /* exponent */ 2)); }\n",
        &[("E0100", "is a method")],
    );
    assert_refusal(
        "bare-abs-line-comment-before-receiver",
        "fn main() { println(abs(// keep\n -7)); }\n",
        &[("E0100", "is a method")],
    );
    // A comment outside every replaced span survives the repair.
    assert_repair(
        "bare-abs-comment-after-receiver",
        "fn main() { println(abs(-7 /* keep */)); }\n",
        &[("E0100", "is a method")],
        "fn main() { println((-7).abs( /* keep */)); }\n",
        Some("7\n"),
    );
    // Negating the i128 minimum in the proof must not overflow.
    assert_refusal(
        "bare-pow-i128-min-exponent",
        "fn main() { println(pow(3, -170141183460469231731687303715884105728)); }\n",
        &[("E0100", "is a method")],
    );
    // An out-of-range literal is not proof: `(128i8).abs()` would
    // still fail E0200, so the edit must not be offered. The signed
    // value is what counts — `-128i8` below is in range and repairs.
    assert_refusal(
        "bare-abs-i8-out-of-range",
        "fn main() { println(abs(128i8)); }\n",
        &[("E0100", "is a method")],
    );
    assert_refusal(
        "bare-abs-i8-below-range",
        "fn main() { println(abs(-129i8)); }\n",
        &[("E0100", "is a method")],
    );
    assert_refusal(
        "bare-pow-u8-out-of-range",
        "fn main() { println(pow(256u8, 2)); }\n",
        &[("E0100", "is a method")],
    );
    assert_refusal(
        "bare-abs-unsuffixed-past-i64",
        "fn main() { println(abs(9223372036854775808)); }\n",
        &[("E0100", "is a method")],
    );
    // (`abs` of the i8 minimum would overflow at runtime; `signum`
    // pins the same in-range bound with a printable result.)
    assert_repair(
        "bare-signum-i8-min",
        "fn main() { println(signum(-128i8)); }\n",
        &[("E0100", "is a method")],
        "fn main() { println((-128i8).signum()); }\n",
        Some("-1\n"),
    );
    assert_repair(
        "bare-pow-u8-in-range",
        "fn main() { println(pow(15u8, 2)); }\n",
        &[("E0100", "is a method")],
        "fn main() { println((15u8).pow(2)); }\n",
        Some("225\n"),
    );
    // Past `i128::MAX` an unsuffixed magnitude rides an artificial
    // `u128` suffix, but its type still comes from context: the
    // rewrite would still fail E0200 here, so it stays help-only.
    // The explicitly suffixed spelling is a proven `u128`.
    assert_refusal(
        "bare-pow-unsuffixed-u128-max",
        "fn main() { println(pow(340282366920938463463374607431768211455, 0)); }\n",
        &[("E0100", "is a method")],
    );
    assert_refusal(
        "bare-pow-unsuffixed-past-i128-max",
        "fn main() { println(pow(170141183460469231731687303715884105728, 0)); }\n",
        &[("E0100", "is a method")],
    );
    assert_refusal(
        "bare-pow-negated-unsuffixed-u128",
        "fn main() { println(pow(-340282366920938463463374607431768211455, 0)); }\n",
        &[("E0100", "is a method")],
    );
    assert_repair(
        "bare-pow-explicit-u128-max",
        "fn main() { println(pow(340282366920938463463374607431768211455u128, 0)); }\n",
        &[("E0100", "is a method")],
        "fn main() { println((340282366920938463463374607431768211455u128).pow(0)); }\n",
        Some("1\n"),
    );
    // An unsuffixed exponent takes the receiver's width: `1e100`
    // fits `f64` but not the `f32` it would be checked against.
    assert_refusal(
        "bare-pow-f32-overflow-exponent",
        "fn main() { println(pow(2.0f32, 1e100)); }\n",
        &[("E0100", "is a method")],
    );
    assert_refusal(
        "bare-powf-f32-overflow-exponent",
        "fn main() { println(powf(2.0f32, -1e100)); }\n",
        &[("E0100", "is a method")],
    );
    assert_repair(
        "bare-pow-f32-normal-exponent",
        "fn main() { println(pow(2.0f32, 3.0)); }\n",
        &[("E0100", "is a method")],
        "fn main() { println((2.0f32).pow(3.0)); }\n",
        Some("8.0\n"),
    );
    assert_repair(
        "bare-pow-f32-suffixed-exponent",
        "fn main() { println(pow(2.0f32, 3.0f32)); }\n",
        &[("E0100", "is a method")],
        "fn main() { println((2.0f32).pow(3.0f32)); }\n",
        Some("8.0\n"),
    );
}

#[test]
fn method_spelling_control_is_unchanged() {
    assert_unchanged(
        "abs-method-control",
        "fn main() {\n    let x: i64 = -7;\n    println(x.abs());\n}\n",
        Some("7\n"),
    );
}

#[test]
fn package_helper_huge_unsuffixed_literal_stays_help_only() {
    // #122: the artificial-u128 mark lived on the file's parse, but a
    // module kept only its items, so the per-module resolver read the
    // imported helper's unsuffixed literal as an explicit `u128` and
    // `karac fix` rewrote it into a still-invalid call. The target is
    // the helper file itself in the package directory: fixing the
    // entry file does not edit an imported module, and `fix .` only
    // proves the CLI cannot read a directory.
    let dir = std::env::temp_dir().join(format!("karac-bare-abs-package-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("kara.toml"),
        "[package]\nname = \"bareabs\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/main.kara"),
        "import helper.value;\nfn main() { value(); }\n",
    )
    .unwrap();
    let karac = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_karac"))
            .current_dir(&dir)
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string()
            + &String::from_utf8_lossy(&out.stderr);
        (out.status.code(), text)
    };

    // Unsuffixed past `i128::MAX`: check/fix/recheck all refuse with
    // the E0100 diagnostic and the helper stays byte-identical.
    let helper = "pub fn value() with writes(Stdout) {\n    println(pow(340282366920938463463374607431768211455, 0));\n}\n";
    std::fs::write(dir.join("src/helper.kara"), helper).unwrap();
    for (args, diagnoses) in [
        (["check", "src/helper.kara"], true),
        (["fix", "src/helper.kara"], false),
        (["check", "src/helper.kara"], true),
    ] {
        let (code, text) = karac(&args);
        assert_eq!(code, Some(1), "{args:?} output:\n{text}");
        if diagnoses {
            assert!(
                text.contains("error[E0100]"),
                "{args:?} must diagnose E0100, not fail some other way:\n{text}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("src/helper.kara")).unwrap(),
            helper,
            "{args:?} must not rewrite the helper:\n{text}"
        );
    }

    // The explicitly suffixed spelling is a proven `u128`: the same
    // package repairs, rechecks clean, and runs to `1`.
    let helper = "pub fn value() with writes(Stdout) {\n    println(pow(340282366920938463463374607431768211455u128, 0));\n}\n";
    std::fs::write(dir.join("src/helper.kara"), helper).unwrap();
    let (code, text) = karac(&["check", "src/helper.kara"]);
    assert_eq!(code, Some(1), "explicit check output:\n{text}");
    assert!(text.contains("error[E0100]"), "explicit check:\n{text}");
    let (code, text) = karac(&["fix", "src/helper.kara"]);
    assert_eq!(code, Some(0), "explicit fix output:\n{text}");
    assert_eq!(
        std::fs::read_to_string(dir.join("src/helper.kara")).unwrap(),
        "pub fn value() with writes(Stdout) {\n    println((340282366920938463463374607431768211455u128).pow(0));\n}\n",
        "explicit fix must rewrite the helper:\n{text}"
    );
    let (code, text) = karac(&["check", "src/helper.kara"]);
    assert_eq!(code, Some(0), "explicit recheck output:\n{text}");
    let (code, text) = karac(&["run", "src/main.kara"]);
    assert_eq!(code, Some(0), "explicit run output:\n{text}");
    assert!(text.contains("1\n"), "explicit run must print 1:\n{text}");
    let _ = std::fs::remove_dir_all(&dir);
}
