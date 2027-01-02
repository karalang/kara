//! The `nil_coalesce_arithmetic` lint (W0326, warn by default),
//! B-2026-12-02-205 from kata 2902: `times.get(x) ?? 0 + 1`, Python's
//! `d.get(x, 0) + 1`, is `times.get(x) ?? (0 + 1)` because `??` binds
//! loosest, so the count stays 1. The lint names the parse and `karac fix`
//! writes `(times.get(x) ?? 0) + 1`. It fires only when the fallback is
//! arithmetic on a number literal: a parenthesized fallback, a `String`
//! payload, and a fallback that starts with a name or a call are left alone.

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn file(src: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-nil-coalesce-arith-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, src).unwrap();
    f
}

fn karac(args: &[&str], f: &std::path::Path) -> (bool, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(f)
        .output()
        .unwrap();
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr),
    )
}

const COUNT: &str = "fn main() {
    let mut times: Map[i64, i64] = Map.new();
    for x in [5, 5, 5].iter() {
        times[x] = times.get(x) ?? 0 + 1;
    }
    println(times[5]);
}
";

#[test]
fn nil_coalesce_arithmetic_warns_and_fix_counts_b_2026_12_02_205() {
    let f = file(COUNT);
    let (ok, out) = karac(&["check"], &f);
    assert!(ok, "a warning, not an error:\n{out}");
    assert!(out.contains("nil_coalesce_arithmetic"), "{out}");
    assert!(out.contains("binds more loosely than `+`"), "{out}");
    let (_, json) = karac(&["check", "--output=json"], &f);
    assert!(json.contains("W0326"), "{json}");
    karac(&["fix"], &f);
    let text = std::fs::read_to_string(&f).unwrap();
    assert!(
        text.contains("times[x] = (times.get(x) ?? 0) + 1;"),
        "{text}"
    );
    let (clean, msg) = karac(&["check"], &f);
    assert!(clean && !msg.contains("nil_coalesce_arithmetic"), "{msg}");
    assert_eq!(karac(&["__mir-run"], &f).1, "3\n");
}

#[test]
fn nil_coalesce_arithmetic_takes_the_leftmost_operand() {
    // `* 3 + 1` after the fallback: the parentheses close after `1`, and
    // the operator named is the `*` written there.
    let f =
        file("fn main() {\n    let o: Option[i64] = Some(4);\n    println(o ?? 1 * 3 + 1);\n}\n");
    let (_, out) = karac(&["check"], &f);
    assert!(out.contains("binds more loosely than `*`"), "{out}");
    karac(&["fix"], &f);
    let text = std::fs::read_to_string(&f).unwrap();
    assert!(text.contains("println((o ?? 1) * 3 + 1);"), "{text}");
    assert_eq!(karac(&["__mir-run"], &f).1, "13\n");
}

#[test]
fn nil_coalesce_arithmetic_leaves_other_shapes_alone() {
    for src in [
        // The fallback reading, written out.
        "fn main() { let o: Option[i64] = None; println(o ?? (0 + 1)); }\n",
        // Already the meant reading.
        "fn main() { let o: Option[i64] = None; println((o ?? 0) + 1); }\n",
        // A fallback that starts with a name or a call can be computed on
        // purpose.
        "fn main() { let o: Option[i64] = None; let n = 7; println(o ?? n + 1); }\n",
        "fn f() -> i64 { 2 }\nfn main() { let o: Option[i64] = None; println(o ?? f() + 1); }\n",
        // `0 - 7` is a negative fallback written out (kata 285).
        "fn main() { let o: Option[i64] = None; println(o ?? 0 - 7); }\n",
        // A `String` payload: `+` there is concatenation of a fallback.
        "fn main() { let o: Option[String] = None; let a = \"x\".to_string(); \
         println(o ?? a + \"y\"); }\n",
    ] {
        let f = file(src);
        let (ok, out) = karac(&["check"], &f);
        assert!(ok, "{src}\n{out}");
        assert!(!out.contains("nil_coalesce_arithmetic"), "{src}\n{out}");
    }
}

#[test]
fn nil_coalesce_arithmetic_reports_once_per_site_b_2027_01_01_3() {
    // Assignment forms infer the right-hand side more than once; the same
    // `??` site must still warn exactly once, in plain and JSON output,
    // while two distinct sites each warn.
    for (src, sites) in [
        (
            "fn main() { let mut counts: Map[i64, i64] = Map.new(); let rem = 1; \
             counts.insert(rem, 4); counts[rem] = counts.get(rem) ?? 0 + 1; \
             println(counts[rem]); }\n",
            1,
        ),
        (
            "fn main() { let mut counts: Map[i64, i64] = Map.new(); let rem = 1; \
             counts.insert(rem, 4); let mut n = 0; n = counts.get(rem) ?? 0 + 1; \
             println(n); }\n",
            1,
        ),
        (
            "fn main() { let o: Option[i64] = Some(4); let mut n = 0; \
             n = o ?? 0 + 1; n = o ?? 0 + 2; println(n); }\n",
            2,
        ),
    ] {
        let f = file(src);
        let (ok, out) = karac(&["check"], &f);
        assert!(ok, "{src}\n{out}");
        assert_eq!(
            out.matches("nil_coalesce_arithmetic").count(),
            sites,
            "{src}\n{out}"
        );
        let (_, json) = karac(&["check", "--output=json"], &f);
        assert_eq!(json.matches("W0326").count(), sites, "{src}\n{json}");
        karac(&["fix"], &f);
        let (clean, msg) = karac(&["check"], &f);
        assert!(clean && !msg.contains("nil_coalesce_arithmetic"), "{msg}");
    }
    // `expect` still counts the firing as fulfilled, with no duplicate or
    // unfulfilled-expectation diagnostic.
    let f = file(&format!("#[expect(nil_coalesce_arithmetic)]\n{COUNT}"));
    let (ok, out) = karac(&["check"], &f);
    assert!(ok && !out.contains("nil_coalesce_arithmetic"), "{out}");
}

#[test]
fn nil_coalesce_arithmetic_obeys_allow() {
    let f = file(&format!("#[allow(nil_coalesce_arithmetic)]\n{COUNT}"));
    let (ok, out) = karac(&["check"], &f);
    assert!(ok && !out.contains("nil_coalesce_arithmetic"), "{out}");
    assert_eq!(karac(&["__mir-run"], &f).1, "1\n");
}
