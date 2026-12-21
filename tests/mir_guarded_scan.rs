//! The original checked arg-min loop and its guarded LLVM version agree,
//! including observable errors when the fast guard fails.
#![cfg(feature = "llvm")]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

const SCAN: &str = r#"
fn picked(data: ref Vec[i32], a: i64, z: i64) -> i64 {
    let mut winner = a;
    for x in a..z {
        let xd = (2 * x - (a + z)).abs();
        let wd = (2 * winner - (a + z)).abs();
        if data[x] < data[winner] or (data[x] == data[winner] and xd < wd) {
            winner = x;
        }
    }
    winner
}
"#;

fn karac() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_karac"));
    cmd.env("KARAC_AUTO_PAR", "0");
    cmd
}

fn build(dir: &Path, source: &str, enabled: bool) -> (Option<PathBuf>, String) {
    std::fs::create_dir_all(dir).unwrap();
    let main = dir.join("main.kara");
    let ir = dir.join(if enabled { "fast.ll" } else { "slow.ll" });
    let bin = dir.join(if enabled { "fast" } else { "slow" });
    std::fs::write(&main, source).unwrap();
    let mut cmd = karac();
    cmd.env("KARAC_MIR_LL", &ir)
        .args(["build", "--release"])
        .arg(main)
        .arg("-o")
        .arg(&bin);
    if enabled {
        cmd.env_remove("KARAC_MIR_GUARDED_SCAN");
    } else {
        cmd.env("KARAC_MIR_GUARDED_SCAN", "0");
    }
    let output = common::output_with_hang_watchdog(cmd, Duration::from_secs(30)).unwrap();
    let ran = common::link_or_skip(if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    });
    (ran.map(|()| bin), std::fs::read_to_string(ir).unwrap())
}

fn dir(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("karac-scan-{tag}-{}", std::process::id()))
}

fn both(dir: &Path, source: &str) -> Option<Output> {
    let (fast, ir) = build(dir, source, true);
    assert!(ir.contains("scan.next:"));
    let (slow, ir) = build(dir, source, false);
    assert!(!ir.contains("scan.next:"));
    let a =
        common::output_with_hang_watchdog(Command::new(fast?), Duration::from_secs(15)).unwrap();
    let b =
        common::output_with_hang_watchdog(Command::new(slow?), Duration::from_secs(15)).unwrap();
    assert_eq!(
        (&a.status, &a.stdout, &a.stderr),
        (&b.status, &b.stdout, &b.stderr)
    );
    Some(a)
}

#[test]
fn mir_guarded_scan_selects_stable_minima() {
    let s = format!(
        "{SCAN}{}",
        r#"
fn main() {
    let data: Vec[i32] = [3, -2, -2, -2, 3, 4];
    println(picked(data, 0, 6));
    println(picked(data, 1, 4));
    println(picked(data, 3, 4));
    println(picked(data, 5, 4));
    println(picked(data, 0, 2));
}
"#
    );
    let Some(a) = both(&dir("wins"), &s) else {
        return;
    };
    assert!(a.status.success());
    assert_eq!(a.stdout, b"3\n2\n3\n5\n1\n");
}

#[test]
fn mir_guarded_scan_keeps_eager_checks() {
    for (name, first, end, error) in [
        ("negative", "-1", "2", "index out of bounds"),
        ("late", "0", "8", "index out of bounds"),
        ("overflow", "1", "9223372036854775807", "integer overflow"),
    ] {
        let s = format!(
            "{SCAN}\nfn main() {{ let v: Vec[i32] = [2, 3]; println(picked(v, {first}, {end})); }}"
        );
        let Some(a) = both(&dir(name), &s) else {
            continue;
        };
        assert!(!a.status.success());
        assert!(String::from_utf8_lossy(&a.stderr).contains(error));
    }
}

#[test]
fn mir_guarded_scan_rejects_other_receivers_and_mutation() {
    let s = SCAN
        .replace(
            "data: ref Vec[i32],",
            "data: ref Vec[i32], other: ref Vec[i32],",
        )
        .replace("data[winner]", "other[winner]");
    let s = format!("{s}\nfn main() {{ let a: Vec[i32] = [2, 3]; let b: Vec[i32] = [3, 2]; println(picked(a, b, 0, 2)); }}");
    let (_, ir) = build(&dir("other"), &s, true);
    assert!(!ir.contains("scan.next:"));

    let s = SCAN
        .replace("data: ref Vec[i32]", "data: mut ref Vec[i32]")
        .replace("winner = x;", "winner = x; data[x] = 0;");
    let s =
        format!("{s}\nfn main() {{ let mut a: Vec[i32] = [3, 2]; println(picked(mut a, 0, 2)); }}");
    let (_, ir) = build(&dir("mutation"), &s, true);
    assert!(!ir.contains("scan.next:"));
}

#[test]
fn mir_guarded_scan_rejects_a_non_strict_tie() {
    let s = SCAN.replace("xd < wd", "xd <= wd");
    let s = format!(
        "{s}\nfn main() {{ let a: Vec[i32] = [3, 2, 1, 1, 2]; println(picked(a, 0, 5)); }}"
    );
    let (exe, ir) = build(&dir("not-strict"), &s, true);
    assert!(!ir.contains("scan.next:"));
    if let Some(exe) = exe {
        let a =
            common::output_with_hang_watchdog(Command::new(exe), Duration::from_secs(15)).unwrap();
        assert!(a.status.success());
        assert_eq!(a.stdout, b"3\n");
    }
}
