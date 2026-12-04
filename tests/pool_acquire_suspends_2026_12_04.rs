//! B-2026-12-04-4, docs/library/pool.md "The pool's effects": `acquire` is
//! charged the factory's set plus `suspends`, always, because it waits for a
//! free item when the pool is exhausted. That holds even when the factory
//! performs nothing.
//!
//! Before, `acquire` was `with F` alone: a pool whose factory only built a
//! value gave `acquire` no atoms at all, so a `pub fn` that acquired checked
//! without declaring `suspends`, and `#[no_effect(suspends)]` did not see the
//! wait. Every refusal below was accepted, and the private functions
//! inferred no `suspends`.

use std::process::Command;

fn karac(args: &[&str], name: &str, src: &str) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!(
        "karac-pool-acq-susp-{name}-{}-{}",
        args[0].trim_start_matches('_'),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(&file)
        .current_dir(&dir)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    out
}

fn text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

const HEAD: &str = "import std.pool.{Pool, PoolError};
import std.time.{Duration};
pub struct Conn { pub id: i64 }
fn mk() -> Result[Conn, i64] { Ok(Conn { id: 1 }) }
fn mk_print() -> Result[Conn, i64] { println(\"mk\"); Ok(Conn { id: 1 }) }
";

/// The effects `karac query effects` infers for `func`, as `verb(resource)`.
/// `tag` names the scratch directory, so tests running at once never share one.
fn inferred(tag: &str, src: &str, func: &str) -> Vec<String> {
    let out = karac(&["query", "effects"], tag, src);
    assert!(out.status.success(), "query effects: {}", text(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let f = v["functions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["function"] == func)
        .unwrap_or_else(|| panic!("no {func} in {v}"));
    f["inferred_effects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let verb = e["verb"].as_str().unwrap();
            let res = e["resource"].as_str().unwrap();
            if res.is_empty() {
                verb.to_string()
            } else {
                format!("{verb}({res})")
            }
        })
        .collect()
}

#[test]
fn pool_acquire_suspends_with_a_pure_factory() {
    let src = format!(
        "{HEAD}fn take() -> bool {{ let p: Pool[Conn, i64] = Pool.new(mk, 1, 1); p.acquire(Duration.ms(1)).is_ok() }}
fn main() {{ println(f\"{{take()}}\"); }}
"
    );
    assert_eq!(inferred("pure", &src, "take"), ["suspends"]);
    let run = karac(&["__mir-run"], "pure-run", &src);
    assert!(run.status.success(), "{}", text(&run));
    assert_eq!(String::from_utf8_lossy(&run.stdout), "true\n");
}

#[test]
fn pool_acquire_suspends_beside_the_factory_set() {
    let src = format!(
        "{HEAD}fn take() -> bool {{ let p: Pool[Conn, i64] = Pool.new(mk_print, 1, 1); p.acquire(Duration.ms(1)).is_ok() }}
fn main() {{ println(f\"{{take()}}\"); }}
"
    );
    let mut got = inferred("print", &src, "take");
    got.sort();
    assert_eq!(got, ["suspends", "writes(Stdout)"]);
}

#[test]
fn pool_acquire_pub_fn_must_declare_suspends() {
    let src = format!(
        "{HEAD}pub fn take(p: ref Pool[Conn, i64]) -> bool {{ p.acquire(Duration.ms(1)).is_ok() }}
fn main() {{ let p: Pool[Conn, i64] = Pool.new(mk, 1, 1); println(f\"{{take(p)}}\"); }}
"
    );
    let out = karac(&["check"], "pub", &src);
    let t = text(&out);
    assert!(!out.status.success(), "accepted:\n{src}");
    assert!(t.contains("E0400") && t.contains("[suspends]"), "{t}");

    let declared = src.replace("-> bool {", "-> bool with suspends {");
    let out = karac(&["check"], "pub-declared", &declared);
    assert!(out.status.success(), "{}", text(&out));
}

#[test]
fn pool_acquire_no_effect_suspends_sees_the_wait() {
    let src = format!(
        "{HEAD}#[no_effect(suspends)]
fn take() -> bool {{ let p: Pool[Conn, i64] = Pool.new(mk, 1, 1); p.acquire(Duration.ms(1)).is_ok() }}
fn main() {{ println(f\"{{take()}}\"); }}
"
    );
    let out = karac(&["check"], "noeff", &src);
    let t = text(&out);
    assert!(!out.status.success(), "accepted:\n{src}");
    assert!(
        t.contains("E_NO_EFFECT_VIOLATED") && t.contains("suspends"),
        "{t}"
    );
}
