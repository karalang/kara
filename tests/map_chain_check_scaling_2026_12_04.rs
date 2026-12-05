//! Type checking a chain of `.map(..)` adapters (B-2026-12-03-86). Each
//! adapter's type nests every earlier one, and resolving a method on it asked
//! `I: Iterator` of the whole tower again, cloning every level, so N maps
//! checked in about N^3: 0.48 s at 100, 2.5 s at 200, 18.9 s at 400. The
//! checker now memoises a bound's answer per closed named type and trait
//! (`TypeEnv::bound_cache`, cleared when an impl is added and at each
//! function's entry): 0.37, 0.82 and 2.85 s. These pin that a long chain
//! still checks and runs, and that a memoised answer never stands in for
//! another type's: `Wrap[Wrap[i64]]` is `Show` in three functions, and
//! `Wrap[Wrap[Plain]]` after it in the same function is still refused.

use std::process::Command;

fn karac(name: &str, src: &str) -> (Option<i32>, String) {
    let dir = std::env::temp_dir().join(format!("karac-map-chain-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.kara");
    std::fs::write(&path, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg("__mir-run")
        .arg(&path)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr),
    )
}

#[test]
fn map_chain_of_200_adapters_checks_and_runs() {
    let maps: String = (0..200)
        .map(|i| format!(".map(|x| x + {})", i % 2))
        .collect();
    let src = format!(
        "fn main() {{
    let v: Vec[i64] = [1, 2, 3];
    let w: Vec[i64] = v.iter(){maps}.collect();
    println(w[2]);
}}
"
    );
    let (code, out) = karac("200", &src);
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(
        out,
        "103
"
    );
}

const SHOW: &str = r#"trait Show {
    fn show(self) -> String;
}

struct Plain {
    v: i64,
}

struct Wrap[T] {
    inner: T,
}

impl Show for i64 {
    fn show(self) -> String { f"i{self}" }
}

impl[T: Show] Show for Wrap[T] {
    fn show(self) -> String { f"w({self.inner.show()})" }
}

impl[T: Show] Wrap[T] {
    fn twice(self) -> String { f"{self.show()}{self.show()}" }
}

fn first() -> String {
    let a = Wrap { inner: Wrap { inner: 3 } };
    a.twice()
}

fn second() -> String {
    let b = Wrap { inner: Wrap { inner: 4 } };
    let c = Wrap { inner: b };
    c.twice()
}

fn main() {
    println(first());
    println(second());
    let d = Wrap { inner: Wrap { inner: 5 } };
    println(d.twice());
}
"#;

#[test]
fn memoised_bound_answers_stay_with_their_type() {
    let (code, out) = karac("show-ok", SHOW);
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(
        out,
        "w(w(i3))w(w(i3))
w(w(w(i4)))w(w(w(i4)))
w(w(i5))w(w(i5))
"
    );
    let bad = SHOW.replace(
        "    println(d.twice());
",
        "    println(d.twice());
    let e = Wrap { inner: Wrap { inner: Plain { v: 1 } } };
    println(e.twice());
",
    );
    assert_ne!(bad, SHOW);
    let (code, out) = karac("show-bad", &bad);
    assert_ne!(code, Some(0), "{out}");
    assert!(
        out.contains("`Wrap[Plain]` does not implement `Show`"),
        "{out}"
    );
}
