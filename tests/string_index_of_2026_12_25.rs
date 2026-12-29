//! B-2026-12-25-11: `index_of()` on text, interp + JIT + AOT.
#[cfg(feature = "llvm")]
use std::path::PathBuf;
use std::process::Command;
const PROGRAM: &str = "fn main() {
    println(\"hello\".index_of(\"l\"));
    println(\"hello\".index_of(\"z\"));
    println(\"éaé\".index_of(\"a\"));
    println(\"éaé\".index_of(\"\"));
    let owned = \"éaé\".to_string();
    println(owned.index_of(\"a\"));
    println(owned);
    let view: Str = owned.as_str();
    println(view.index_of(\"a\"));
    let g: Fn(Str, Str) -> Option[i64] = Str.index_of;
    println(g(view, \"a\"));
    let f: Fn(String, Str) -> Option[i64] = String.index_of;
    println(f(\"abc\".to_string(), \"c\"));
}
";
const EXPECTED: &str = "Some(2)
None
Some(2)
Some(0)
Some(2)
éaé
Some(2)
Some(2)
Some(2)
";
#[cfg(feature = "llvm")]
fn program() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-string-index-of-{}", std::process::id()));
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
fn string_index_of_interp() {
    let out = karac::mir::lower::run_source(PROGRAM)
        .unwrap_or_else(|e| panic!("{e}"))
        .output;
    assert_eq!(out, EXPECTED);
}
#[cfg(feature = "llvm")]
#[test]
fn string_index_of_jit_and_aot() {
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
fn string_index_of_invalid_arguments_name_index_of() {
    for (source, wanted) in [
        (
            "fn main() { println(\"aa\".index_of()); }",
            "'index_of' expects 1 argument",
        ),
        (
            "fn main() { println(\"aa\".index_of(42)); }",
            "'index_of' takes a `Str` pattern",
        ),
        (
            "fn main() { println(\"éaé\".index_of('a')); }",
            "'index_of' takes a `Str` pattern, found 'char': write it as `\"a\"`",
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
                .any(|d| d.message.contains("'find' expects") || d.message.contains("'find' takes")),
            "{source}: {errors:?}"
        );
    }
}

#[test]
fn string_index_of_closure_fix_uses_byte_offset_and_predicate_hint() {
    let source = r#"fn main() {
    let s = "éaé".to_string();
    println(s.index_of(|c| c == 'a'));
}
"#;
    let errors = karac::check_source(source);
    assert!(
        errors.iter().any(|d| d.severity == "error"
            && d.message
                .contains("`index_of` takes a `Str` pattern, not a closure")
            && d.message.contains("char_indices().find")),
        "{errors:?}"
    );
    let path = std::env::temp_dir().join(format!(
        "karac-string-index-of-fix-{}.kara",
        std::process::id()
    ));
    std::fs::write(&path, source).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(["fix", path.to_str().unwrap()])
        .output()
        .expect("karac fix");
    let after = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    assert!(
        after.contains("s.char_indices().find(|(_, c)| c == 'a').map(|(i, _)| i)"),
        "{after}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        karac::mir::lower::run_source(&after).unwrap().output,
        "Some(2)\n"
    );

    let source = r#"fn main() {
    let s = "éaé";
    let pred = |c: char| c == 'a';
    println(s.index_of(pred));
}
"#;
    let errors = karac::check_source(source);
    assert!(
        errors.iter().any(|d| d.severity == "error"
            && d.message.contains("'index_of' takes a `Str` pattern")
            && d.message.contains("s.char_indices().find")),
        "{errors:?}"
    );
}
