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
    let dir = std::env::temp_dir().join(format!("karac-char-repeat-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("main.kara");
    std::fs::write(&file, PROGRAM).expect("write");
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
    assert!(
        out.status.success(),
        "{lane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), WANT, "{lane}");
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
