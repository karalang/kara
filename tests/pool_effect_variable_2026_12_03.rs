//! B-2026-12-03-58: `Pool[T, E, with F]` carries its factory's effects as an
//! effect variable (docs/library/pool.md, "The pool's effects"). `acquire`
//! is `with F`, so a `par` branch that acquires conflicts only with what the
//! factory (and its health check) actually does. Before, the factory's
//! effects were unknown to the par check, and every program here that
//! acquires inside a `par` branch was refused.
//!
//! The six programs under `fixtures/pool_effect_variable/` are sweep 10's
//! cancellation matrix shapes (a branch acquires, the other fails and
//! cancels it at each suspension point); they print their teardown, so they
//! also pin that a cancelled acquire gives its slot back.

mod common;

use std::process::Command;

fn karac(args: &[&str], name: &str, src: &str) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!(
        "karac-pool-effvar-{name}-{}-{}",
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
        .env("KARAC_HASH_SEED", "1")
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    out
}

/// `karac check` accepts `src`, and the interpreter (and, with the backend,
/// the compiled program and its ASan build) prints `want`.
fn accepted_and_prints(name: &str, src: &str, want: &str) {
    let check = karac(&["check"], name, src);
    assert!(
        check.status.success(),
        "{name}: check: {}{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run", "__mir-llvm-asan"]
    } else {
        &["__mir-run"]
    };
    for cmd in backends {
        let out = karac(&[cmd], name, src);
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        // Only a failed link may skip: a refusal, a runtime error or a
        // sanitizer report fails (B-2026-11-21-8).
        if *cmd != "__mir-run"
            && common::link_or_skip(if out.status.success() {
                Ok(())
            } else {
                Err(err.clone())
            })
            .is_none()
        {
            continue;
        }
        assert!(out.status.success(), "{name}: {cmd}: {err}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            want,
            "{name}: {cmd}\n{src}"
        );
    }
}

/// `karac check` refuses `src` with a `par` conflict naming `writes(Stdout)`.
fn refused_stdout_conflict(name: &str, src: &str) {
    let check = karac(&["check"], name, src);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    assert!(!check.status.success(), "{name}: accepted:\n{src}");
    assert!(
        text.contains("E0418") && text.contains("writes(Stdout)"),
        "{name}: {text}"
    );
}

macro_rules! matrix_pin {
    ($test:ident, $file:literal) => {
        #[test]
        fn $test() {
            accepted_and_prints(
                stringify!($test),
                include_str!(concat!("fixtures/pool_effect_variable/", $file, ".kara")),
                include_str!(concat!("fixtures/pool_effect_variable/", $file, ".out")),
            );
        }
    };
}

matrix_pin!(pool_effvar_par_pool_owned, "par-pool-owned");
matrix_pin!(pool_effvar_par_pool_defers, "par-pool-defers");
matrix_pin!(pool_effvar_par_pool_nested, "par-pool-nested");
matrix_pin!(pool_effvar_par_poolfactory_owned, "par-poolfactory-owned");
matrix_pin!(pool_effvar_par_poolfactory_guard, "par-poolfactory-guard");
matrix_pin!(pool_effvar_par_poolfactory_iter, "par-poolfactory-iter");

#[test]
fn pool_effvar_pure_factory_acquires_beside_a_sleep() {
    accepted_and_prints(
        "pure",
        r#"import std.pool.{Pool};
import std.time.{Duration, sleep};
fn main() {
    let p: Pool[i64, String] = Pool.new(|| Ok(7), 1, 4);
    let (a, b) = par { { sleep(Duration.ms(10)); 1 }, { let c = p.acquire(Duration.ms(100)); 2 } };
    println(f"{a + b}");
}
"#,
        "3\n",
    );
}

#[test]
fn pool_effvar_parameter_spells_the_set() {
    // The parameter names F; the sibling branch writes nothing.
    accepted_and_prints(
        "param",
        r#"import std.pool.{Pool};
import std.time.{Duration, sleep};
fn host(p: ref Pool[i64, String, with writes(Stdout)]) -> i64 {
    let (a, b) = par { { sleep(Duration.ms(5)); 1 }, { let c = p.acquire(Duration.ms(100)); 2 } };
    a + b
}
fn main() {
    let p = Pool.new(|| { println("made"); Ok(7) }, 1, 4);
    println(f"{host(p)}");
}
"#,
        "made\n3\n",
    );
}

#[test]
fn pool_effvar_stored_handlers_through_a_parameter() {
    // The same solving for a user struct with an effect variable, reached
    // through a parameter whose type leaves the set to the caller.
    accepted_and_prints(
        "bus",
        r#"import std.time.{Duration, sleep};
struct Bus[with E] {
    handlers: Vec[Fn(i64) + CrossTask with E],
}
impl[with E] Bus[with E] {
    fn register(mut ref self, h: escaping Fn(i64) + CrossTask with E) { self.handlers.push(h); }
    fn emit(self, e: i64) with E { for h in self.handlers { h(e); } }
}
fn host(b: ref Bus) -> i64 {
    let (x, y) = par { { sleep(Duration.ms(10)); 1 }, { b.emit(3); 2 } };
    x + y
}
fn main() {
    let mut b = Bus { handlers: Vec.new() };
    b.register(|e| { let _ = e + 1; });
    let (x, y) = par { { sleep(Duration.ms(10)); 1 }, { b.emit(3); 2 } };
    println(f"{x + y} {host(b)}");
}
"#,
        "3 3\n",
    );
}

#[test]
fn pool_effvar_printing_factory_conflicts_with_a_printing_branch() {
    refused_stdout_conflict(
        "factory",
        r#"import std.pool.{Pool};
import std.time.{Duration, sleep};
fn main() {
    let p: Pool[i64, String] = Pool.new(|| { println("made"); Ok(7) }, 1, 4);
    let (a, b) = par { { println("x"); 1 }, { let c = p.acquire(Duration.ms(100)); 2 } };
}
"#,
    );
}

#[test]
fn pool_effvar_printing_health_check_conflicts_with_a_printing_branch() {
    refused_stdout_conflict(
        "check",
        r#"import std.pool.{Pool};
import std.time.{Duration, sleep};
fn main() {
    let p: Pool[i64, String] = Pool.new(|| Ok(7), 1, 4).with_health_check(|v| { println("chk"); true });
    let (a, b) = par { { println("x"); 1 }, { let c = p.acquire(Duration.ms(100)); 2 } };
}
"#,
    );
}

#[test]
fn pool_effvar_parameter_set_conflicts_with_a_printing_branch() {
    refused_stdout_conflict(
        "paramset",
        r#"import std.pool.{Pool};
import std.time.{Duration, sleep};
fn host(p: ref Pool[i64, String, with writes(Stdout)]) -> i64 {
    let (a, b) = par { { println("x"); 1 }, { let c = p.acquire(Duration.ms(100)); 2 } };
    a + b
}
fn main() {
    let p = Pool.new(|| { println("made"); Ok(7) }, 1, 4);
    println(f"{host(p)}");
}
"#,
    );
}

/// `karac check` refuses `src` with a `par` conflict on what the pool's
/// parameter holds, left open in a `pub` function.
fn refused_open_parameter(name: &str, src: &str) {
    let check = karac(&["check"], name, src);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    assert!(!check.status.success(), "{name}: accepted:\n{src}");
    assert!(
        text.contains("E0418") && text.contains("`calls(in p1)`"),
        "{name}: {text}"
    );
}

#[test]
fn pool_effvar_pub_fn_does_not_solve_its_parameter_through_callers() {
    // Review ruling 2026-12-03: a `pub` function's parameter set comes from
    // its signature, never its callers, though the only caller here passes
    // a pure factory.
    refused_open_parameter(
        "pub_unspelled",
        r#"import std.pool.{Pool};
import std.time.{Duration, sleep};
pub fn host(p: ref Pool[i64, String]) -> i64 with reads(Clock) suspends {
    let (a, b) = par { { sleep(Duration.ms(5)); 1 }, { let c = p.acquire(Duration.ms(100)); 2 } };
    a + b
}
fn main() {
    let p = Pool.new(|| Ok(7), 1, 4);
    println(f"{host(p)}");
}
"#,
    );
}

#[test]
fn pool_effvar_pub_fn_spelled_parameter() {
    // The set the parameter spells is the truth, since every value passed
    // is checked to fit it (B-2026-12-03-60); the sibling only sleeps.
    accepted_and_prints(
        "pub_spelled",
        r#"import std.pool.{Pool};
import std.time.{Duration, sleep};
pub fn host(p: ref Pool[i64, String, with writes(Stdout)]) -> i64 with reads(Clock) writes(Stdout) suspends {
    let (a, b) = par { { sleep(Duration.ms(5)); 1 }, { let c = p.acquire(Duration.ms(100)); 2 } };
    a + b
}
fn main() {
    let p = Pool.new(|| { println("made"); Ok(7) }, 1, 4);
    println(f"{host(p)}");
}
"#,
        "made\n3\n",
    );
}
