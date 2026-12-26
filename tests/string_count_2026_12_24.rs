//! B-2026-12-24-4: `count()` on text, interp + JIT + AOT.
#[cfg(feature = "llvm")]
use std::path::PathBuf;
#[cfg(feature = "llvm")]
use std::process::Command;
const PROGRAM: &str = "fn main() {
    println(\"111\".count(\"1\"));
    println(\"aaa\".count(\"aa\"));
    println(\"abc\".count(\"\"));
    println(\"abc\".count(\"z\"));
    let s = \"ééé\".to_string();
    println(s.count(\"é\"));
    println(\"é😀\".count(\"\"));
    println(\"\".count(\"\"));
    println(\"\".count(\"x\"));
    let view: Str = s.as_str();
    let needle = \"é\".to_string();
    println(view.count(needle.as_str()));
    let f: Fn(String, Str) -> i64 = String.count;
    println(f(\"abab\".to_string(), \"ab\"));
}
";
const EXPECTED: &str = "3
1
4
0
3
3
1
0
3
2
";
#[cfg(feature = "llvm")]
fn program() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-string-count-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.kara");
    std::fs::write(&file, PROGRAM).unwrap();
    file
}
#[cfg(feature = "llvm")]
fn karac(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .output()
        .expect("karac");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}
#[test]
fn string_count_interp() {
    let out = karac::mir::lower::run_source(PROGRAM)
        .unwrap_or_else(|e| panic!("{e}"))
        .output;
    assert_eq!(out, EXPECTED);
}
#[cfg(feature = "llvm")]
#[test]
fn string_count_jit_and_aot() {
    let file = program();
    let f = file.to_str().unwrap();
    for mode in ["run", "__mir-llvm-run"] {
        let (ok, out) = karac(&[mode, f]);
        assert!(ok, "{mode}: {out}");
        assert_eq!(out, EXPECTED, "{mode}");
    }
    let dir = file.parent().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .args(["build", "main.kara"])
        .output()
        .expect("karac build");
    let (ok, out) = (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    assert!(ok, "{out}");
    let out = Command::new(dir.join("main")).output().expect("aot exe");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), EXPECTED);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn string_count_invalid_arguments_name_count() {
    for (source, wanted) in [
        (
            "fn main() { println(\"aa\".count()); }",
            "'count' expects 1 argument",
        ),
        (
            "fn main() { println(\"aa\".count(42)); }",
            "'count' expects a String substring",
        ),
    ] {
        let errors = karac::check_source(source);
        assert!(
            errors
                .iter()
                .any(|d| d.severity == "error" && d.message.contains(wanted)),
            "{source}: {errors:?}"
        );
        assert!(
            !errors
                .iter()
                .any(|d| d.message.contains("'contains' expects")),
            "{source}: {errors:?}"
        );
    }
}
