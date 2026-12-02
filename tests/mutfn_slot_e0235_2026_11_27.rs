//! B-2026-11-27-69: a once-callable closure handed to a slot declared
//! `MutFn(...)` is refused with E0235 (core semantics §9.6), and the message
//! names the slot as written. The resolved function type carries no kind, so
//! the message said `'Fn()'` for an `own MutFn()` parameter. A function
//! parameter, a method parameter and a `let` annotation written `MutFn()`
//! each say `'MutFn()'` now; a slot written `Fn()` still says `'Fn()'`.

use std::path::PathBuf;
use std::process::Command;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str, src: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "karac-mutfn-slot-e0235-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("main.kara"), src).unwrap();
        Scratch(dir)
    }

    fn check(&self) -> (bool, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_karac"))
            .current_dir(&self.0)
            .arg("check")
            .arg("main.kara")
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr),
        )
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The E0235 lines of `src`'s check, each cut at its first `;`.
fn e0235(name: &str, src: &str) -> Vec<String> {
    let (ok, out) = Scratch::new(name, src).check();
    assert!(!ok, "{name}: expected a refusal, got:\n{out}");
    out.lines()
        .filter(|l| l.starts_with("error[E0235]"))
        .map(|l| l.split(';').next().unwrap_or(l).to_string())
        .collect()
}

#[test]
fn mutfn_param_slot_is_named_mutfn_in_e0235() {
    let got = e0235(
        "fn",
        "fn twice(f: own MutFn()) { let mut f = f; f(); f(); }
fn main() {
    let ticket = \"t\".to_string();
    twice(|| { let u = ticket; println(u); });
}
",
    );
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].ends_with("where 'MutFn()' is expected"), "{got:?}");
}

#[test]
fn mutfn_method_param_and_let_slots_are_named_mutfn_in_e0235() {
    let got = e0235(
        "method",
        "struct Runner { n: i64 }
impl Runner {
    fn twice(self, f: own MutFn()) { let mut f = f; f(); f(); }
}
fn main() {
    let r = Runner { n: 1 };
    let a = \"a\".to_string();
    r.twice(|| { let u = a; println(u); });
    let c = \"c\".to_string();
    let mut g: MutFn() = || { let u = c; println(u); };
    g();
}
",
    );
    assert_eq!(got.len(), 2, "{got:?}");
    for line in &got {
        assert!(line.ends_with("where 'MutFn()' is expected"), "{got:?}");
    }
}

#[test]
fn fn_slot_beside_a_mutfn_one_is_still_named_fn_in_e0235() {
    let got = e0235(
        "plain",
        "fn twice(f: own MutFn()) { let mut f = f; f(); f(); }
fn keep(f: own Fn()) { f(); }
fn main() {
    let a = \"a\".to_string();
    twice(|| println(\"ok\"));
    keep(|| { let u = a; println(u); });
}
",
    );
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].ends_with("where 'Fn()' is expected"), "{got:?}");
}
