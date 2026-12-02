//! B-2026-12-02-231: a closure that calls a `mut ref self` trait method on a
//! captured value of a generic parameter's type was refused E0517 "cannot
//! mutably borrow `t`: it is reached through a shared `ref`". The MIR
//! builder read a method's receiver mode only for a callee with a
//! definition, so a trait method called on a `T: Trait` value read as a read
//! and the capture was lent shared. The same closure over a concrete struct
//! was accepted. Kata 1993's differential met it running each arm's calls
//! through one generic function.

use std::process::{Command, Stdio};

fn karac(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("karac")
}

fn text(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout)
}

fn run(tag: &str, src: &str) -> (std::process::Output, std::process::Output) {
    let path = std::env::temp_dir().join(format!("karac-k1993-{tag}-{}.kara", std::process::id()));
    std::fs::write(&path, src).unwrap();
    let file = path.to_str().unwrap();
    let check = karac(&["check", file]);
    let run = karac(&["__mir-run", file]);
    let _ = std::fs::remove_file(&path);
    (check, run)
}

const BUMP: &str = "trait Bump {
    fn bump(mut ref self) -> i64;
    fn peek(ref self) -> i64;
}

struct C {
    n: i64,
}

impl Bump for C {
    fn bump(mut ref self) -> i64 {
        self.n += 1;
        self.n
    }

    fn peek(ref self) -> i64 {
        self.n
    }
}
";

#[test]
fn a_map_closure_calls_a_mut_self_trait_method_on_a_generic_capture() {
    let src = format!(
        "{BUMP}
fn generic[T: Bump](b: own T) -> Vec[i64] {{
    let mut t = b;
    (0..3).map(|_| t.bump()).collect()
}}

fn main() {{
    let mut c = C {{ n: 10 }};
    let concrete: Vec[i64] = (0..3).map(|_| c.bump()).collect();
    println(f\"{{generic(C {{ n: 0 }})}} {{concrete}}\");
}}
"
    );
    let (check, out) = run("map", &src);
    assert!(
        check.status.success(),
        "check refused it:\n{}",
        text(&check)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "[1, 2, 3] [11, 12, 13]\n",
        "{}",
        text(&out)
    );
}

#[test]
fn a_local_closure_writes_its_generic_capture_through_a_trait_method() {
    let src = format!(
        "{BUMP}
fn twice[T: Bump](b: own T) -> i64 {{
    let mut t = b;
    let mut f = || t.bump();
    f();
    f()
}}

fn main() {{
    println(f\"{{twice(C {{ n: 30 }})}}\");
}}
"
    );
    let (check, out) = run("local", &src);
    assert!(
        check.status.success(),
        "check refused it:\n{}",
        text(&check)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "32\n",
        "{}",
        text(&out)
    );
}

/// A `ref self` trait method still reads its receiver: two closures may
/// hold the generic capture at once.
#[test]
fn two_closures_read_a_generic_capture_through_a_ref_self_trait_method() {
    let src = format!(
        "{BUMP}
fn both[T: Bump](b: own T) -> i64 {{
    let t = b;
    let f = || t.peek();
    let g = || t.peek() * 10;
    f() + g()
}}

fn main() {{
    println(f\"{{both(C {{ n: 4 }})}}\");
}}
"
    );
    let (check, out) = run("read", &src);
    assert!(
        check.status.success(),
        "check refused it:\n{}",
        text(&check)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "44\n",
        "{}",
        text(&out)
    );
}
