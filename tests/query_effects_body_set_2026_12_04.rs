//! B-2026-12-04-5: `karac query effects` lists a function's
//! `inferred_effects` as what its body performs, and its clause under
//! `declared_effects` alone, so a clause wider than the body shows. The
//! inferred set had been seeded from the clause, so `pub fn p0() with
//! suspends` listed `suspends` as inferred. What callers are charged is
//! unchanged: still the clause.

use std::process::Command;

const SRC: &str = "effect resource R0;
fn f2(n: i64) -> i64 { n + 1 }
pub fn p0(n: i64) with suspends { let _ = f2(n); }
pub fn p1() with reads(R0) suspends { }
fn main() { p0(1); p1(); }
";

fn query(target: &str) -> String {
    let dir = std::env::temp_dir().join(format!("karac-body-set-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("e.kara"), SRC).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(["query", "effects", target])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// The `"inferred_effects"` and `"declared_effects"` text of `function` in
/// the whole-program output.
fn entry(all: &str, function: &str) -> (String, String) {
    let at = all
        .find(&format!("{{\"function\":\"{function}\""))
        .unwrap_or_else(|| panic!("{function} in {all}"));
    let e = &all[at..];
    let inf = &e[e.find("\"inferred_effects\":").unwrap() + 19..];
    let inf = &inf[..inf.find("],\"declared_effects\"").unwrap() + 1];
    let dec = &e[e.find("\"declared_effects\":").unwrap() + 19..];
    // Up to the next function's entry, or the end of the list.
    let dec = &dec[..dec.find("{\"function\"").unwrap_or(dec.len())];
    (inf.to_string(), dec.to_string())
}

#[test]
fn a_clause_wider_than_the_body_is_not_listed_as_inferred() {
    let all = query("e.kara");
    let (inf, dec) = entry(&all, "p0");
    assert_eq!(inf, "[{\"verb\":\"panics\",\"resource\":\"\"}]", "{all}");
    assert!(dec.contains("\"suspends\""), "{all}");
    let (inf, dec) = entry(&all, "p1");
    assert_eq!(inf, "[]", "{all}");
    assert!(
        dec.contains("\"reads\"") && dec.contains("\"suspends\""),
        "{all}"
    );
}

#[test]
fn a_caller_is_still_charged_the_clause() {
    let all = query("e.kara");
    let (inf, _) = entry(&all, "main");
    assert!(
        inf.contains("{\"verb\":\"reads\",\"resource\":\"R0\"}") && inf.contains("\"suspends\""),
        "{all}"
    );
}

#[test]
fn the_one_function_query_shows_the_body_set_too() {
    let one = query("e.kara.p0");
    assert!(
        one.contains("\"inferred_effects\":[{\"verb\":\"panics\",\"resource\":\"\"}]"),
        "{one}"
    );
    assert!(
        one.contains("\"declared_effects\":[{\"verb\":\"suspends\""),
        "{one}"
    );
}
