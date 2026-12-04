//! B-2026-12-04-16: a program that both matches (`std.regex`) and normalizes
//! (`String.normalize`) links the runtime archive built with both features,
//! `libkarac_runtime_regex_unicode.a`, on `karac build` and the ASan lane, as
//! the interpreter and `karac run` already ran it. Two opt-in archives each
//! carry the whole runtime, so linking both is `multiple definition`.
//! The compiled lanes skip, saying so, where the combined archive is not built.
#![cfg(feature = "llvm")]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const BOTH: &str = "import std.regex.{Regex};

fn main() {
    let n = \"e\\u{301}\".normalize(NormalizationForm.Nfc);
    match Regex.compile(\"\\u{e9}\") {
        Ok(re) => println(f\"{re.is_match(n.as_str())} {n.len()}\"),
        Err(_) => println(\"err\"),
    }
}
";

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let d = std::env::temp_dir().join(format!("karac-opt-ins-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("both.kara"), BOTH).unwrap();
        Scratch(d)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn karac(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .env("KARAC_THREADS", "1")
        .env_remove("KARAC_RUNTIME")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// False, saying so, when the combined archive is not built here.
fn archive_built(out: &Output) -> bool {
    let err = text(&out.stderr);
    if err.contains("libkarac_runtime_regex_unicode.a` — not found") {
        eprintln!("skipping: libkarac_runtime_regex_unicode.a is not built (CLAUDE.md's recipe)");
        return false;
    }
    true
}

#[test]
fn regex_and_normalize_together_run_interpreted() {
    let s = Scratch::new("interp");
    let out = karac(&s.0, &["run", "--interp", "both.kara"]);
    assert_eq!(text(&out.stdout), "true 2\n", "{}", text(&out.stderr));
}

#[test]
fn regex_and_normalize_together_build_and_run() {
    let s = Scratch::new("build");
    let build = karac(&s.0, &["build", "both.kara"]);
    if !archive_built(&build) {
        return;
    }
    if common::link_or_skip(if build.status.success() {
        Ok(())
    } else {
        Err(text(&build.stderr))
    })
    .is_none()
    {
        return;
    }
    let out = Command::new(s.0.join("both")).output().unwrap();
    assert_eq!(text(&out.stdout), "true 2\n", "{}", text(&out.stderr));
}

#[test]
fn regex_and_normalize_together_run_under_asan() {
    let s = Scratch::new("asan");
    let out = karac(&s.0, &["__mir-llvm-asan", "both.kara"]);
    if !archive_built(&out) {
        return;
    }
    let err = text(&out.stderr);
    if err.contains("asan") && err.contains("not found") || err.contains("libclang_rt.asan") {
        eprintln!("skipping: no ASan runtime here: {err}");
        return;
    }
    assert_eq!(text(&out.stdout), "true 2\n", "{err}");
}
