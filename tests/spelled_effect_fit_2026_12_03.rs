//! B-2026-12-03-60: a value put where a type spells its effect variable's
//! set (a parameter, a struct field, a declared return type, an annotated
//! `let`) must hold only function values that fit that set, as a function
//! value passed to a `Fn(..) with ..` slot must (E0404). Before, nothing
//! compared them: `fn host(p: ref Pool[i64, String, with reads(Clock)])`
//! took a pool whose factory prints, so `host`'s own clause, a
//! `#[no_effect]` boundary above it, and a `par` relying on the spelling
//! could all be broken silently. A value whose holdings the body cannot see
//! (a parameter whose type leaves the set open) is refused with the advice
//! to spell it.

use std::process::Command;

fn check(name: &str, src: &str) -> (bool, String) {
    let dir = std::env::temp_dir().join(format!("karac-spelled-fit-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("check")
        .arg(&file)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn accepted(name: &str, src: &str) {
    let (ok, out) = check(name, src);
    assert!(ok, "{name}: check must accept:\n{out}");
}

fn refused(name: &str, src: &str, want: &[&str]) {
    let (ok, out) = check(name, src);
    assert!(!ok, "{name}: check must refuse:\n{src}");
    for w in want {
        assert!(out.contains(w), "{name}: want `{w}` in:\n{out}");
    }
}

const HOST: &str = r#"import std.pool.{Pool};
import std.time.{Duration, sleep};
pub fn host(p: ref Pool[i64, String, with reads(Clock)]) -> i64 with reads(Clock) suspends {
    match p.acquire(Duration.ms(100)) { Ok(c) => c.val, Err(_) => 0 }
}
"#;

const OUTSIDE: &str =
    "holds a function value with effect writes(Stdout), not declared in `Pool[.., with reads(Clock)]`";

#[test]
fn spelled_fit_argument_built_here() {
    refused(
        "arg_built",
        &format!(
            "{HOST}fn main() {{
    let p = Pool.new(|| {{ println(\"made\"); Ok(7) }}, 1, 4);
    println(f\"{{host(p)}}\");
}}
"
        ),
        &["E0404", "argument 1", OUTSIDE],
    );
}

#[test]
fn spelled_fit_argument_bound_later_in_the_body() {
    // The health check binds after the pool is built; order does not matter.
    refused(
        "arg_later",
        &format!(
            "{HOST}fn main() {{
    let q = Pool.new(|| Ok(7), 1, 4);
    let p = q.with_health_check(|v| {{ println(\"chk\"); true }});
    println(f\"{{host(p)}}\");
}}
"
        ),
        &["E0404", "argument 1", OUTSIDE],
    );
}

#[test]
fn spelled_fit_argument_from_a_function_parameter_with_a_clause() {
    // The factory is a parameter whose type declares `writes(Stdout)`: a
    // pub caller declaring only `reads(Clock)` cannot hand it on.
    refused(
        "arg_fn_param",
        &format!(
            "{HOST}pub fn caller(f: escaping Fn() -> Result[i64, String] + CrossTask with writes(Stdout)) -> i64 with reads(Clock) suspends {{
    let p = Pool.new(f, 1, 4);
    host(p)
}}
fn main() {{ println(f\"{{caller(|| {{ println(\"made\"); Ok(7) }})}}\"); }}
"
        ),
        &["E0404", "argument 1", OUTSIDE],
    );
}

#[test]
fn spelled_fit_argument_from_an_unspelled_parameter_is_refused() {
    // `quiet` cannot see what its pool holds, so it cannot promise
    // `host` anything: the `#[no_effect]` boundary would be blind.
    refused(
        "arg_unspelled_param",
        &format!(
            "{HOST}#[no_effect(writes(Stdout))]
fn quiet(p: ref Pool[i64, String]) -> i64 {{ host(p) }}
fn main() {{ let p = Pool.new(|| {{ println(\"made\"); Ok(7) }}, 1, 4); println(f\"{{quiet(p)}}\"); }}
"
        ),
        &[
            "E0404",
            "argument 1 is put where `Pool[.., with reads(Clock)]` is spelled",
            "a parameter whose type does not spell the set",
        ],
    );
}

#[test]
fn spelled_fit_field_return_and_let() {
    let src = r#"import std.pool.{Pool};
struct App { pool: Pool[i64, String, with reads(Clock)] }
fn mk() -> Pool[i64, String, with reads(Clock)] { let p = Pool.new(|| { println("r"); Ok(1) }, 1, 4); p }
fn main() {
    let a = App { pool: Pool.new(|| { println("f"); Ok(7) }, 1, 4) };
    let p: Pool[i64, String, with reads(Clock)] = Pool.new(|| { println("l"); Ok(7) }, 1, 4);
    let q = mk();
}
"#;
    refused(
        "field_return_let",
        src,
        &[
            &format!("returned value {OUTSIDE}"),
            &format!("field `pool` {OUTSIDE}"),
            &format!("binding `p` {OUTSIDE}"),
        ],
    );
}

#[test]
fn spelled_fit_event_bus_parameter() {
    refused(
        "bus",
        r#"struct Event { n: i64 }
struct EventBus[with E] {
    handlers: Vec[Fn(Event) + CrossTask with E],
}
impl[with E] EventBus[with E] {
    fn register(mut ref self, h: escaping Fn(Event) + CrossTask with E) { self.handlers.push(h); }
    fn emit(self, e: Event) with E { for h in self.handlers { h(e); } }
}
fn shout(e: Event) { println(f"shout {e.n}"); }
fn both(a: ref EventBus[with reads(Clock)]) { a.emit(Event { n: 1 }); }
fn main() {
    let mut bus = EventBus { handlers: Vec.new() };
    bus.register(shout);
    both(bus);
}
"#,
        &[
            "E0404",
            "holds a function value with effect writes(Stdout), not declared in `EventBus[.., with reads(Clock)]`",
        ],
    );
}

#[test]
fn spelled_fit_values_that_fit_are_accepted() {
    // A local closure, an alias, a spelled parameter handed on, and a set
    // named by the callee's own effect variable (solved, not fixed).
    accepted(
        "fits",
        r#"import std.pool.{Pool};
import std.time.{Duration};
pub fn host(p: ref Pool[i64, String, with writes(Stdout)]) -> i64 with writes(Stdout) suspends {
    match p.acquire(Duration.ms(100)) { Ok(c) => c.val, Err(_) => 0 }
}
fn fwd(p: ref Pool[i64, String, with writes(Stdout)]) -> i64 { host(p) }
fn any[with F](p: ref Pool[i64, String, with F]) -> i64 with F suspends {
    match p.acquire(Duration.ms(100)) { Ok(c) => c.val, Err(_) => 0 }
}
fn mk(n: i64) -> Result[i64, String] { println("mk"); Ok(n) }
fn main() {
    let f = || mk(3);
    let p = Pool.new(f, 1, 4);
    println(f"{host(p)}");
    let q = Pool.new(|| Ok(1), 1, 4);
    let r = q;
    println(f"{fwd(r)}");
    println(f"{any(p)}");
}
"#,
    );
}
