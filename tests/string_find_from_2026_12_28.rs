//! B-2026-12-25-11 (partial): text find_from with byte offsets and native parity.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"fn main() {
    println("hello hello".find_from("l", 3));
    println("aaa".find_from("aa", 1));
    println("abc".find_from("a", 1));
    println("éaé".find_from("a", 0));
    println("éaé".find_from("a", 1));
    println("éaé".find_from("a", 2));
    println("éaé".find_from("é", 3));
    println("éaé".find_from("", 5));
    println("éaé".find_from("", 6));
    println("éaé".find_from("", -1));
    println("".find_from("", 0));
    let s = "éaé".to_string();
    println(s.find_from("é", 2));
    println(s);
    let v: Str = s.as_str();
    println(v.find_from("a", 2));
    let g: Fn(Str, Str, i64) -> Option[i64] = Str.find_from;
    println(g(v, "é", 2));
    let f: Fn(String, Str, i64) -> Option[i64] = String.find_from;
    println(f("abcabc".to_string(), "bc", 2));
    println(v.find("a"));
    println(v.index_of("a"));
    let small: i32 = 1;
    println("abc".find_from("b", small));
    let neg: i8 = -1;
    println("abc".find_from("a", neg));
    let off: u8 = 200;
    println("xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxb".find_from("b", off));
    let high: u32 = 4294967295;
    println("abc".find_from("a", high));
    let xs: Vec[i32] = [1];
    for lent in xs.iter() {
        println("abc".find_from("b", lent));
    }
    let low: i64 = -9223372036854775807 - 1;
    let max: i64 = 9223372036854775807;
    println("abc".find_from("", low));
    println("abc".find_from("", max));
    println("abc".find_from("", 3));
    println("abc".find_from("a", 3));
    println("é".find_from("", 1));
    println("é".find_from("", 2));
    let long = "x".repeat(40001);
    let high16: u16 = 40000;
    println(long.find_from("x", high16));
    let offsets: Vec[u8] = [200];
    for lent in offsets.iter() {
        println(long.find_from("x", lent));
    }
    println(g(long.as_str(), "x", off));
}
"#;
const WANT: &str = "Some(3)\nSome(1)\nNone\nSome(2)\nNone\nSome(2)\nSome(3)\nSome(5)\nNone\nNone\nSome(0)\nSome(3)\néaé\nSome(2)\nSome(3)\nSome(4)\nSome(2)\nSome(2)\nSome(1)\nNone\nSome(200)\nNone\nSome(1)\nNone\nNone\nSome(3)\nNone\nNone\nSome(2)\nSome(40000)\nSome(200)\nSome(200)\n";

fn program(tag: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-string-find-from-{tag}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("main.kara");
    std::fs::write(&file, source).expect("write");
    file
}
fn run(mode: &str, path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(mode)
        .arg(path)
        .output()
        .expect("karac")
}
fn check(out: Output, lane: &str) {
    assert!(
        out.status.success(),
        "{lane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), WANT, "{lane}");
}
#[test]
fn find_from_boundary_interp() {
    let file = program("interp", PROGRAM);
    check(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
#[cfg(feature = "llvm")]
#[test]
fn find_from_native_matches_interpreter() {
    let file = program("native", PROGRAM);
    for mode in ["run", "__mir-llvm-run"] {
        check(run(mode, &file), mode);
    }
    let dir = file.parent().unwrap();
    let exe = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .args(["build", "main.kara", "-o"])
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    check(Command::new(exe).output().expect("AOT"), "AOT");
    let _ = std::fs::remove_dir_all(dir);
}
#[test]
fn find_from_rejects_invalid_offsets_and_arity() {
    for (tag, source, code) in [
        (
            "reject-bool",
            r#"fn main() { println("abc".find_from("a", true)); }
"#,
            "E0200",
        ),
        (
            "reject-char-pattern",
            r#"fn main() { println("abc".find_from('b', 0)); }
"#,
            "E0200",
        ),
        (
            "reject-extra",
            r#"fn main() { println("abc".find_from("a", 0, 1)); }
"#,
            "E0202",
        ),
        (
            "reject-float",
            r#"fn main() { println("abc".find_from("a", 1.2)); }
"#,
            "E0200",
        ),
        (
            "reject-method-wide",
            r#"fn main() {
    let f: Fn(Str, Str, i64) -> Option[i64] = Str.find_from;
    let n: u128 = 18446744073709551616;
    println(f("abc", "a", n));
}
"#,
            "E0200",
        ),
        (
            "reject-missing",
            r#"fn main() { println("abc".find_from("a")); }
"#,
            "E0202",
        ),
        (
            "reject-old-extra",
            r#"fn main() { println("abc".find("a", 0)); }
"#,
            "E0202",
        ),
        (
            "reject-str",
            r#"fn main() { println("abc".find_from("a", "x")); }
"#,
            "E0200",
        ),
        (
            "reject-u64",
            r#"fn main() { let n:u64 = 1; println("abc".find_from("a", n)); }
"#,
            "E0200",
        ),
        (
            "reject-wide",
            r#"fn main() { let n: u128 = 18446744073709551616; println("abc".find_from("a", n)); }
"#,
            "E0200",
        ),
    ] {
        let file = program(tag, source);
        let out = run("check", &file);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains(code) && !err.contains("E0516"),
            "{tag}: {err}"
        );
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

// B-2026-12-29-2: direct find_from offsets must not silently wrap.
#[test]
fn find_from_rejects_out_of_range_suffixed_offsets() {
    for (tag, literal) in [
        ("positive-u128", "18446744073709551616u128"),
        ("positive-i128", "18446744073709551617i128"),
        ("negative-i128", "-18446744073709551615i128"),
        ("upper-u128", "340282366920938463463374607431768211455u128"),
    ] {
        let source = format!(r#"fn main() {{ println("abc".find_from("b", {literal})); }}"#);
        let file = program(tag, &source);
        let out = run("check", &file);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success()
                && err.contains("E0200")
                && err.contains("out of range for 'i64'")
                && !err.contains("E0516"),
            "{tag}: {err}"
        );
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
