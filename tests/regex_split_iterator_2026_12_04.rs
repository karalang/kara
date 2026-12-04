//! B-2026-12-03-46: `Regex.split` is regex.md's `impl Iterator[Item = Str]`,
//! the pieces of the text as views into it, found one at a time. It
//! returned a `Vec[String]` of copies.

use std::process::{Command, Stdio};

fn run(src: &str) -> String {
    let dir = std::env::temp_dir().join(format!("karac-rxsplit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.kara"), src).unwrap();
    let karac = |cmd: &str| {
        Command::new(env!("CARGO_BIN_EXE_karac"))
            .args([cmd, "main.kara"])
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let c = karac("check");
    let err = String::from_utf8_lossy(&c.stderr).into_owned();
    assert!(c.status.success() && !err.contains("error"), "{err}");
    let r = karac("__mir-run");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    String::from_utf8_lossy(&r.stdout).into_owned()
}

#[test]
fn regex_split_yields_views_lazily() {
    let out = run(r#"import std.regex.{Regex};

fn pieces(re: ref Regex, s: Str) -> impl Iterator[Item = Str] {
    re.split(s)
}

fn main() {
    match Regex.compile("[,;] *") {
        Ok(re) => {
            let text = "a, b;c,,d";
            let all: Vec[Str] = re.split(text).collect();
            println(pieces(re, text).count());
            println(f"{all.len()} {all}");
            let first = re.split(text).next() ?? "none";
            println(first);
            println(re.split(",x,").count());
            let long = "x,".repeat(100000);
            println(re.split(long.as_str()).take(2).count());
        }
        Err(e) => println(e.message),
    }
}
"#);
    assert_eq!(out, "5\n5 [a, b, c, , d]\na\n3\n2\n");
}
