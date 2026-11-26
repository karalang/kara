//! B-2026-12-04-7: `let m: i64 = v.iter().max().unwrap()` over a
//! `Vec[i32]` passed `karac check` and stored the reference itself as the
//! number: the compiled program printed the element's address, and the
//! interpreter stopped at the first comparison, "Gt on Ref(..) and
//! Int(3)". So did `v.first().unwrap()`, `v.last().unwrap()`,
//! `v.iter().next().unwrap()` and `.unwrap_or(0)`; a `let` of the same
//! type, a bound `ref` and an assignment were read as they should be
//! (kata 1425's differential). A `let` whose value is a `ref` to a
//! narrower number now reads it and widens the value, as an assignment
//! does (B-2026-11-08-67).

use std::process::{Command, Output, Stdio};

fn karac(tag: &str, backend: &str, src: &str) -> Output {
    let path = std::env::temp_dir().join(format!(
        "karac-kata-1425-{tag}-{backend}-{}.kara",
        std::process::id()
    ));
    std::fs::write(&path, src).expect("write");
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(backend)
        .arg(&path)
        .stdin(Stdio::null())
        .output()
        .expect("karac");
    let _ = std::fs::remove_file(&path);
    out
}

fn backends() -> &'static [&'static str] {
    if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    }
}

/// `src` prints `want` on every backend.
fn prints(tag: &str, src: &str, want: &str) {
    for b in backends() {
        let out = karac(tag, b, src);
        let (stdout, stderr) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert_eq!(
            (out.status.code(), stdout.as_ref()),
            (Some(0), want),
            "{tag} on {b}: {stderr}"
        );
    }
}

#[test]
fn kata_1425_let_widens_a_ref_number_it_reads() {
    let src = "fn main() {
    let v: Vec[i32] = [10, 2, -10, 5, 20];
    let most: i64 = v.iter().max().unwrap();
    let least: i64 = v.iter().min().unwrap();
    let first: i64 = v.first().unwrap();
    let last: i64 = v.last().unwrap_or(0);
    let next: f64 = v.iter().next().unwrap();
    let b: Vec[u8] = [200, 7];
    let byte: i32 = b.iter().max().unwrap();
    println(f\"{most} {least} {first} {last} {next} {byte}\");
    println(f\"{most > 3} {least + most * 1000000000} {first * last}\");
}
";
    prints(
        "widen",
        src,
        "20 -10 10 20 10.0 200\ntrue 19999999990 200\n",
    );
}
