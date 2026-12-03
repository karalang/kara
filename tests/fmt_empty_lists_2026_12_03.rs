//! `karac fmt` writes an empty list so that it still parses: an empty
//! effect clause on a `dyn` type or a function type stays `with ()`
//! (B-2026-12-03-4; it was written `with ,` in a struct field), and the
//! other empty forms (bodies, literals, unit and tuple types) round-trip.
//! Each program is formatted, then formatted again: the second pass must
//! equal the first, and the formatted program must still run.

use std::process::Command;

fn karac(args: &[&str], dir: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

fn round_trip(tag: &str, src: &str, expect_out: &str, must_contain: &[&str]) {
    let dir = std::env::temp_dir().join(format!("karac-fmt-empty-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.kara"), src).unwrap();
    let once = karac(&["fmt", "a.kara"], &dir);
    assert!(
        once.status.success(),
        "{tag}: {}",
        String::from_utf8_lossy(&once.stderr)
    );
    let once = String::from_utf8(once.stdout).unwrap();
    for s in must_contain {
        assert!(once.contains(s), "{tag}: `{s}` missing from:\n{once}");
    }
    std::fs::write(dir.join("b.kara"), &once).unwrap();
    let twice = karac(&["fmt", "b.kara"], &dir);
    assert!(
        twice.status.success(),
        "{tag}: the formatted file does not parse: {}\n{once}",
        String::from_utf8_lossy(&twice.stderr)
    );
    assert_eq!(
        String::from_utf8(twice.stdout).unwrap(),
        once,
        "{tag}: not idempotent"
    );
    let run = karac(&["run", "b.kara"], &dir);
    assert!(
        run.status.success(),
        "{tag}: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), expect_out, "{tag}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_effect_clause_on_a_dyn_field_stays_with_unit() {
    round_trip(
        "dyn",
        "trait Sh { fn area(self) -> i64; }\n\
         struct Sq { s: i64 }\n\
         impl Sh for Sq { fn area(self) -> i64 { self.s * self.s } }\n\
         struct Holder { s: dyn Sh with () }\n\
         fn takes(f: Fn() -> i64 with ()) -> i64 { f() }\n\
         fn one() -> i64 { 1 }\n\
         fn main() { let h = Holder { s: Sq { s: 3 } }; println(h.s.area()); println(takes(one)); }\n",
        "9\n1\n",
        &["s: dyn Sh with (),", "f: Fn() -> i64 with ()"],
    );
}

#[test]
fn other_empty_lists_round_trip() {
    round_trip(
        "empty",
        "struct E {}\n\
         trait M {}\n\
         impl M for E {}\n\
         marker trait Tag {}\n\
         type Pair = ((), ());\n\
         fn h(f: Fn() -> ()) { f() }\n\
         fn main() {\n\
             let a: Vec[i64] = [];\n\
             let m: Map[String, i64] = [:];\n\
             let p: Pair = ((), ());\n\
             let e = E {};\n\
             h(|| {});\n\
             let _ = (p, e);\n\
             println(f\"{a.len()} {m.len()}\");\n\
         }\n",
        "0 0\n",
        &["struct E {}", "[:]", "((), ())"],
    );
}
