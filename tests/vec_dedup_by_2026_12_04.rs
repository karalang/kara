//! `Vec.dedup_by_key` and `Vec.dedup_by` (kata 2941, B-2026-12-02-212):
//! the first of each run stays, `dedup_by` is given the later element
//! first, and the dropped elements drop in order, as Rust's do. And a
//! method that does not exist no longer draws a second error from the body
//! of the closure passed to it, naming an unsolved type (`'?T7'`).

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const PROGRAM: &str = "struct Noisy { id: i64, key: i64 }

impl Drop for Noisy {
    fn drop(mut ref self) {
        println(f\"drop {self.id}\");
    }
}

fn main() {
    let mut runs: Vec[(i64, i64)] = [(4, 0), (4, 1), (2, 2), (2, 3), (1, 4)].to_vec();
    runs.dedup_by_key(|run| run.0);
    let mut words = [\"a\", \"A\", \"b\"].to_vec();
    words.dedup_by(|a, b| a.to_lowercase() == b.to_lowercase());
    println(f\"{runs} {words}\");
    let mut v: Vec[Noisy] = Vec.new();
    for (i, k) in [1, 1, 2, 2, 2, 3].iter().enumerate() {
        v.push(Noisy { id: i, key: *k });
    }
    v.dedup_by_key(|n| n.key);
    println(f\"kept {v.len()}\");
    let mut w = [3, 3, 4, 9, 9].to_vec();
    w.dedup_by(|later, kept| later == kept);
    let mut e: Vec[i64] = Vec.new();
    e.dedup_by_key(|x| *x);
    println(f\"{w} {e.len()}\");
}
";

const WANT: &str = "[(4, 0), (2, 2), (1, 4)] [a, b]\ndrop 1\ndrop 3\ndrop 4\nkept 3\n[3, 4, 9] 0\ndrop 0\ndrop 2\ndrop 5\n";

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str, src: &str) -> Scratch {
        let d = std::env::temp_dir().join(format!("karac-dedup-by-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("main.kara"), src).unwrap();
        Scratch(d)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn karac(s: &Scratch, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(&s.0)
        .env("KARAC_THREADS", "1")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn dedup_by_key_and_dedup_by_keep_the_first_of_each_run_interpreted() {
    let s = Scratch::new("interp", PROGRAM);
    let out = karac(&s, &["run", "--interp", "main.kara"]);
    assert_eq!(text(&out.stdout), WANT, "{}", text(&out.stderr));
}

#[test]
fn an_unknown_method_draws_no_error_from_its_closure_body() {
    let s = Scratch::new(
        "cascade",
        "fn main() {\n    let mut runs: Vec[(i64, i64)] = [(4, 0), (4, 1)].to_vec();\n    runs.dedup_by_keyz(|run| run.0);\n}\n",
    );
    let out = karac(&s, &["check", "main.kara"]);
    let err = text(&out.stderr);
    let errors: Vec<&str> = err.lines().filter(|l| l.starts_with("error[")).collect();
    assert_eq!(errors.len(), 1, "{err}");
    assert!(errors[0].contains("no method 'dedup_by_keyz'"), "{err}");
    assert!(!err.contains("?T"), "{err}");
}

#[cfg(feature = "llvm")]
#[test]
fn dedup_by_key_and_dedup_by_keep_the_first_of_each_run_compiled() {
    for lane in ["__mir-llvm-run", "__mir-llvm-asan"] {
        let s = Scratch::new(lane.trim_start_matches('_'), PROGRAM);
        let out = karac(&s, &[lane, "main.kara"]);
        assert_eq!(text(&out.stdout), WANT, "{lane}: {}", text(&out.stderr));
    }
}
