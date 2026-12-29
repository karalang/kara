//! B-2026-12-29-1: unsigned lossless widening into native i64 library arguments.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"fn main() {
    let n: u8 = 200;
    let xs: Vec[i64] = Vec.filled(n, 7);
    println(xs.len());
    let a: Vec[i64] = Vec.filled(201, 7);
    println(a.get(n));
    println(a.last(n));
    println(a.get(n as i64));
    let hi: u16 = 40000;
    let b: Vec[i64] = Vec.filled(40001, 9);
    println(b.get(hi));
    let mut c: Vec[i64] = Vec.filled(201, 7);
    c[200] = 99;
    println(c.remove(n));
    println(c.len());
    let mut d: Vec[i64] = Vec.filled(201, 7);
    d.truncate(n);
    println(d.len());
    let mut e: Vec[i64] = Vec.filled(201, 7);
    e.insert(n, 99);
    println(e[200]);
    let neg: i8 = -1;
    println(a.get(neg));
    let offsets: Vec[u8] = [200];
    for lent in offsets.iter() { println(a.get(lent)); }
    let offset32: u32 = 200;
    println(a.get(offset32));
    let x: u8 = 127;
    println(a.get(x));
    let y: u8 = 128;
    println(a.get(y));
    let z: i32 = 200;
    println(a.get(z));
    let i: i64 = 200;
    println(a.get(i));
}
"#;
const WANT: &str = "200\nSome(7)\nSome(7)\nSome(7)\nSome(9)\n99\n200\n200\n99\nNone\nSome(7)\nSome(7)\nSome(7)\nSome(7)\nSome(7)\nSome(7)\n";

fn program(tag: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-unsigned-bridge-{tag}-{}",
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
fn unsigned_bridge_interp() {
    let file = program("interp", PROGRAM);
    check(run("__mir-run", &file), "interpreter");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
#[cfg(feature = "llvm")]
#[test]
fn unsigned_bridge_native_parity() {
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
fn unsigned_bridge_rejects_lossy_variables() {
    for (tag, source) in [
        (
            "reject-i128",
            r#"fn main() { let n:i128=200; let a:Vec[i64]=Vec.filled(201,7); println(a.get(n)); }
"#,
        ),
        (
            "reject-u128",
            r#"fn main() { let n:u128=200; let a:Vec[i64]=Vec.filled(201,7); println(a.get(n)); }
"#,
        ),
        (
            "reject-u64",
            r#"fn main() { let n:u64=200; let a:Vec[i64]=Vec.filled(201,7); println(a.get(n)); }
"#,
        ),
    ] {
        let file = program(tag, source);
        let out = run("check", &file);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains("E0200") && !err.contains("E0516"),
            "{tag}: {err}"
        );
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
