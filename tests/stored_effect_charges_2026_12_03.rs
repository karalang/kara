//! Where a function value stored in a value with an effect variable is
//! charged (design.md § Effect variables, review-thread ruling 2026-12-03).
//!
//! B-2026-12-03-61: a call whose clause names the variable (`bus.emit(e)`)
//! was charged nothing, and the struct-literal storing rule of
//! B-2026-11-19-22 skipped the charge where the handler was named, so
//! nobody paid: a `pub fn` that built a bus and emitted on it, one that
//! emitted on a bus another `pub fn` returned as `EventBus[with
//! writes(Stdout)]`, and one that took such a bus as a parameter all
//! checked clean with no clause, and printed. Now the call is charged the
//! set the receiver's type spells, and a handler is charged where it is
//! named unless the value it goes into flows straight into a place whose
//! type spells the set.
//!
//! B-2026-12-03-59: so building a pool (or a bus through a constructor or
//! `register`) in a `pub fn` whose return type spells the set charges the
//! builder nothing, as building one through a struct literal already did.

use std::process::Command;

fn check(name: &str, src: &str) -> (bool, String) {
    let dir = std::env::temp_dir().join(format!(
        "karac-stored-charges-{name}-{}",
        std::process::id()
    ));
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

fn refused(name: &str, src: &str, want: &str) {
    let (ok, out) = check(name, src);
    assert!(!ok, "{name}: check must refuse:\n{src}");
    assert!(out.contains(want), "{name}: want `{want}` in:\n{out}");
}

const BUS: &str = "pub struct Event { pub n: i64 }
pub struct EventBus[with E] {
    handlers: Vec[Fn(Event) + CrossTask with E],
}
impl[with E] EventBus[with E] {
    pub fn new() -> EventBus[with E] { EventBus { handlers: Vec.new() } }
    pub fn register(mut ref self, h: escaping Fn(Event) + CrossTask with E) { self.handlers.push(h); }
    pub fn emit(self, e: Event) with E { for h in self.handlers { h(e); } }
}
fn shout(e: Event) { println(f\"shout {e.n}\"); }
pub fn mk() -> EventBus[with writes(Stdout)] { EventBus { handlers: [|e| shout(e)] } }
";

fn program(body: &str) -> String {
    format!("{BUS}{body}\nfn main() {{ }}\n")
}

fn undeclared(f: &str) -> String {
    format!("public function '{f}' performs effects [writes(Stdout)] but has no effect declaration")
}

#[test]
fn stored_charges_build_and_emit_in_one_function() {
    refused(
        "go",
        &program(
            "pub fn go() {
    let b = EventBus { handlers: [|e| shout(e)] };
    b.emit(Event { n: 1 });
}",
        ),
        &undeclared("go"),
    );
    accepted(
        "go_declared",
        &program(
            "pub fn go() with writes(Stdout) {
    let b = EventBus { handlers: [|e| shout(e)] };
    b.emit(Event { n: 1 });
}",
        ),
    );
}

#[test]
fn stored_charges_emit_on_a_returned_spelled_bus() {
    refused(
        "user",
        &program(
            "pub fn user() {
    let b = mk();
    b.emit(Event { n: 1 });
}",
        ),
        &undeclared("user"),
    );
    accepted(
        "user_declared",
        &program(
            "pub fn user() with writes(Stdout) {
    let b = mk();
    b.emit(Event { n: 1 });
}",
        ),
    );
}

#[test]
fn stored_charges_emit_on_a_spelled_parameter() {
    refused(
        "user2",
        &program(
            "pub fn user2(b: ref EventBus[with writes(Stdout)]) {
    b.emit(Event { n: 1 });
}",
        ),
        &undeclared("user2"),
    );
    accepted(
        "user2_declared",
        &program(
            "pub fn user2(b: ref EventBus[with writes(Stdout)]) with writes(Stdout) {
    b.emit(Event { n: 1 });
}",
        ),
    );
}

#[test]
fn stored_charges_building_into_a_spelled_return_charges_nothing() {
    // B-2026-12-03-59: a constructor and `register`, and `Pool.new`.
    accepted(
        "build",
        &format!(
            "import std.pool.{{Pool}};
{}
pub fn mk2() -> EventBus[with writes(Stdout)] {{
    let mut b = EventBus.new();
    b.register(|e| shout(e));
    b
}}
pub fn mk_pool() -> Pool[i64, String, with writes(Stdout)] {{
    Pool.new(|| {{ println(\"made\"); Ok(7) }}, 1, 4)
}}
",
            program("")
        ),
    );
}

#[test]
fn stored_charges_building_into_an_unspelled_return_keeps_the_charge() {
    // Nobody downstream can see the set, so the builder pays.
    refused(
        "build_unspelled",
        "import std.pool.{Pool};
pub fn mk_pool() -> Pool[i64, String] {
    Pool.new(|| { println(\"made\"); Ok(7) }, 1, 4)
}
fn main() { }
",
        &undeclared("mk_pool"),
    );
}
