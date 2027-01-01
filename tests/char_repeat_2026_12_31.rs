//! B-2026-12-25-12: char.repeat(n) builds a String; n <= 0 is empty.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"
fn main() {
    println('a'.repeat(3));
    println('x'.repeat(0).len());
    println('x'.repeat(-2).len());
    println('é'.repeat(2));
    let c: char = 'z';
    println(c.repeat(1));
    println('😀'.repeat(2));
}
"#;
const WANT: &str = "aaa\n0\n0\néé\nz\n😀😀\n";

fn program(tag: &str) -> PathBuf {
    program_src(tag, PROGRAM)
}
fn program_src(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-char-repeat-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("main.kara");
    std::fs::write(&file, src).expect("write");
    file
}
fn run(mode: &str, path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(mode)
        .arg(path)
        .current_dir(path.parent().unwrap())
        .output()
        .expect("karac")
}
fn check(out: Output, lane: &str) {
    check_want(out, lane, WANT);
}
fn check_want(out: Output, lane: &str, want: &str) {
    assert!(
        out.status.success(),
        "{lane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), want, "{lane}");
}
fn lanes(tag: &str, src: &str, want: &str) {
    let file = program_src(tag, src);
    for mode in ["__mir-run", "run"] {
        check_want(run(mode, &file), mode, want);
    }
    #[cfg(feature = "llvm")]
    {
        check_want(run("__mir-llvm-run", &file), "JIT", want);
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
        check_want(Command::new(exe).output().expect("AOT"), "AOT", want);
    }
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
#[test]
fn char_repeat_lanes() {
    let file = program("lanes");
    for mode in ["__mir-run", "run"] {
        check(run(mode, &file), mode);
    }
    #[cfg(feature = "llvm")]
    {
        check(run("__mir-llvm-run", &file), "JIT");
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
    }
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

/// A program's own top-level `repeat` shadows the library's iterator
/// `repeat`, but must not rename the `char.repeat` / `String.repeat`
/// methods out of the way with it (the WASM gate failure on the
/// #110+#111 batch: `rename_clashing_library_items` rewrote every
/// library `repeat` token, leaving no `String.repeat` to dispatch to).
#[test]
fn char_repeat_beside_user_repeat() {
    lanes(
        "shadow",
        r#"
fn repeat(n: i64) -> i64 { n * 2 }
fn main() {
    println(repeat(21));
    println('a'.repeat(3));
    println("ab".repeat(2));
}
"#,
        "42\naaa\nabab\n",
    );
}
