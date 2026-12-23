//! The remaining closed-set CLI values — cache sub-mode,
//! `--simd-report` level, `--monomorphization-budget` key — name
//! the likely member when mistyped.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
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
fn a_mistyped_cache_sub_mode_names_the_candidate() {
    let (ok, out) = karac(&["cache", "inf"]);
    assert!(!ok);
    assert!(
        out.contains("unknown `karac cache` sub-mode 'inf'; did you mean 'info'?"),
        "{out}"
    );
}

#[test]
fn a_mistyped_simd_report_level_names_the_candidate() {
    let (ok, out) = karac(&["build", "--simd-report=verbos", "nope.kara"]);
    assert!(!ok);
    assert!(
        out.contains("unknown --simd-report level 'verbos'; did you mean 'verbose'?"),
        "{out}"
    );
}

#[test]
fn a_mistyped_budget_key_names_the_candidate() {
    let (ok, out) = karac(&["build", "--monomorphization-budget=wrn:5", "nope.kara"]);
    assert!(!ok);
    assert!(
        out.contains("unknown key 'wrn'; did you mean 'warn'?"),
        "{out}"
    );
}
