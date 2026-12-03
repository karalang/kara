//! B-2026-12-03-GEN: an impl may name its parameters apart from its
//! struct's (`struct Box2[U]`, `impl[T: Sh] Box2[T]`). A field read on
//! `self` came back typed by the struct's name, `U`, which no bound in the
//! impl names, so every method call on it was refused.

use std::process::Command;

fn run(tag: &str, src: &str) -> String {
    let dir = std::env::temp_dir().join(format!("karac-impl-params-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.kara"), src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(["run", "a.kara"])
        .current_dir(&dir)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{tag}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn an_impl_names_its_parameters_apart_from_its_struct() {
    let src = "trait Sh { fn area(self) -> i64; }
struct A { w: i64 }
impl Sh for A { fn area(self) -> i64 { self.w } }
struct Box2[U] { v: U }
impl[T: Sh] Box2[T] {
    fn get(self) -> i64 { self.v.area() }
}
struct Pair[K, V] { k: K, v: V }
impl[A2, B2] Pair[A2, B2] {
    fn swap(own self) -> Pair[B2, A2] { Pair { k: self.v, v: self.k } }
}
fn main() {
    let b = Box2 { v: A { w: 5 } };
    let p = Pair { k: 1, v: \"one\" }.swap();
    println(f\"{b.get()} {p.k} {p.v}\");
}
";
    assert_eq!(run("box", src), "5 one 1\n");
}
