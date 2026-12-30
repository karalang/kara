//! B-2026-12-25-11: String.windows owned Vec[String].
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"fn detached() -> Vec[String] {
    let local = "éa😀".to_string();
    local.windows(2)
}
fn main() {
    println("abcd".windows(2));
    println("abcd".windows(1));
    println("abcd".windows(4));
    println("abcd".windows(5));
    println("".windows(1));
    println("éaé".windows(2));
    let s = "xyz".to_string();
    println(s.windows(2));
    println(s);
    let hi: u8 = 200;
    println("abcd".windows(hi));
    let wide: u16 = 40000;
    println("abcd".windows(wide));
    let wide32: u32 = 4294967295;
    println("abcd".windows(wide32));
    let large: i64 = 4294967297;
    println("abcd".windows(large));
    println("abcd".windows(i64.MAX));
    let ns: Vec[u8] = [2, 200];
    for n in ns.iter() { println("abcd".windows(n)); }
    let view: Str = s.as_str();
    println(view.windows(2));
    let f: Fn(Str, i64) -> Vec[String] = Str.windows;
    println(f(view, 2));
    let g: Fn(String, i64) -> Vec[String] = String.windows;
    println(g("a😀é".to_string(), 2));
    println(detached());
}
"#;
const WANT: &str = "[ab, bc, cd]\n[a, b, c, d]\n[abcd]\n[]\n[]\n[éa, aé]\n[xy, yz]\nxyz\n[]\n[]\n[]\n[]\n[]\n[ab, bc, cd]\n[]\n[xy, yz]\n[xy, yz]\n[a😀, 😀é]\n[éa, a😀]\n";

fn program(tag: &str, source: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("karac-string-windows-{tag}-{}", std::process::id()));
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
fn windows_boundary_interp() {
    let file = program("interp", PROGRAM);
    check(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
#[cfg(feature = "llvm")]
#[test]
fn windows_native_matches_interpreter() {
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

fn panic_source(expr: &str) -> String {
    format!("fn main() {{ println(\"before\"); println({expr}); println(\"after\"); }}")
}

const INVALID_SIZE: &[&str] = &[
    r#""abcd".windows(0)"#,
    r#""abcd".windows(-1)"#,
    r#""".windows(0)"#,
];

fn check_panic(out: Output, lane: &str, expr: &str) {
    assert!(!out.status.success(), "{lane}: accepted {expr}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("windows: size must be positive"),
        "{lane}: {expr}: {err}"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "before\n");
}

#[test]
fn windows_invalid_sizes_interp() {
    for (i, expr) in INVALID_SIZE.iter().enumerate() {
        let file = program(&format!("invalid-interp-{i}"), &panic_source(expr));
        assert!(run("check", &file).status.success());
        check_panic(run("__mir-run", &file), "interpreter", expr);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

#[cfg(feature = "llvm")]
#[test]
fn windows_invalid_sizes_native() {
    for (i, expr) in INVALID_SIZE.iter().enumerate() {
        let file = program(&format!("invalid-native-{i}"), &panic_source(expr));
        for mode in ["run", "__mir-llvm-run"] {
            check_panic(run(mode, &file), mode, expr);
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
        check_panic(Command::new(exe).output().unwrap(), "AOT", expr);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn windows_rejects_invalid_argument_types_and_arity() {
    for (i, (expr, code)) in [
        (r#""abc".windows()"#, "E0202"),
        (r#""abc".windows(1, 2)"#, "E0202"),
        (r#""abc".windows("x")"#, "E0200"),
        (r#""abc".windows(2.5)"#, "E0200"),
        (r#""abc".windows(18446744073709551617u128)"#, "E0200"),
    ]
    .iter()
    .enumerate()
    {
        let file = program(
            &format!("reject-{i}"),
            &format!("fn main() {{ println({expr}); }}"),
        );
        let out = run("check", &file);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains(code) && !err.contains("E0516"),
            "{expr}: {err}"
        );
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
