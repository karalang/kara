//! B-2026-12-25-11 (partial): `capitalize()` on text, interp + JIT + AOT.
#[cfg(feature = "llvm")]
use std::path::PathBuf;
#[cfg(feature = "llvm")]
use std::process::Command;
const PROGRAM: &str = "fn main() {
    println(\"hELLO\".capitalize());
    println(\"\".capitalize().len());
    println(\"éLAN\".capitalize());
    let f: Fn(String) -> String = String.capitalize;
    println(f(\"wORLD\".to_string()));
    let owned: String = \"hELLO\".to_string();
    println(f\"{owned.capitalize()} {owned}\");
    let view: Str = \"aBC\";
    println(view.capitalize());
    println(\"ßETA\".capitalize());
    println(\"ΟΣ\".capitalize());
}
";
const EXPECTED: &str = "Hello
0
Élan
World
Hello hELLO
Abc
SSeta
Οσ
";
#[cfg(feature = "llvm")]
fn program() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-string-capitalize-{}", std::process::id()));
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
fn string_capitalize_interp() {
    let out = karac::mir::lower::run_source(PROGRAM)
        .unwrap_or_else(|e| panic!("{e}"))
        .output;
    assert_eq!(out, EXPECTED);
}
#[cfg(feature = "llvm")]
#[test]
fn string_capitalize_jit_and_aot() {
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
    let out = Command::new(dir.join(format!("main{}", std::env::consts::EXE_SUFFIX)))
        .output()
        .expect("aot exe");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), EXPECTED);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn string_capitalize_invalid_argument_and_char_receiver() {
    for (source, wanted) in [
        (
            "fn main() { println(\"aa\".capitalize(42)); }",
            "'capitalize' takes no arguments",
        ),
        (
            "fn main() { println('a'.capitalize()); }",
            "no method 'capitalize'",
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
            !errors.iter().any(|d| d.message.contains("'count' expects")),
            "{source}: {errors:?}"
        );
    }
}
