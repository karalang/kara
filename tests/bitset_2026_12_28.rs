//! B-2026-12-24-6 (partial): packed BitSet membership and index contract.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PROGRAM: &str = r#"fn main() {
    let mut b = BitSet.new();
    println(b.count());
    println(b.contains(0));
    println(b.contains(-64));
    b.clear(-64);
    b.clear(123);
    println(b.count());
    b.set(0);
    b.set(63);
    b.set(64);
    b.set(127);
    b.set(128);
    b.set(63);
    println(b.count());
    println(b.contains(63));
    println(b.contains(62));
    println(b.contains(127));
    println(b.contains(-1));
    b.clear(-1);
    println(b.contains(63));
    b.clear(63);
    println(b.contains(63));
    println(b.count());
    b.clear(999);
    println(b.count());
}
"#;
const WANT: &str = "0\nfalse\nfalse\n0\n5\ntrue\nfalse\ntrue\nfalse\ntrue\nfalse\n4\n4\n";
const PANIC: &str = "BitSet index must be nonnegative";

fn program(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-bitset-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("main.kara");
    std::fs::write(&file, src).expect("write");
    file
}

fn run(mode: &str, file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .args([mode])
        .arg(file)
        .output()
        .expect("karac")
}

fn check(out: Output, lane: &str, negative: bool) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    if negative {
        assert!(!out.status.success(), "{lane}: accepted negative set index");
        assert!(stderr.contains(PANIC), "{lane}: {stderr}");
        assert!(out.stdout.is_empty(), "{lane}: reached after set");
    } else {
        assert!(out.status.success(), "{lane}: {stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), WANT, "{lane}");
    }
}

fn cases() -> [(&'static str, String, bool); 3] {
    [
        ("boundary", PROGRAM.to_owned(), false),
        (
            "negative1",
            "fn main() { let mut b = BitSet.new(); b.set(0); b.set(-1); println(1); }".into(),
            true,
        ),
        (
            "negative64",
            "fn main() { let mut b = BitSet.new(); b.set(-64); println(1); }".into(),
            true,
        ),
    ]
}

#[test]
fn bitset_interpreter() {
    for (tag, src, negative) in cases() {
        let file = program(&format!("interp-{tag}"), &src);
        check(run("__mir-run", &file), tag, negative);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

#[cfg(feature = "llvm")]
#[test]
fn bitset_jit_and_aot() {
    for (tag, src, negative) in cases() {
        let file = program(&format!("native-{tag}"), &src);
        for mode in ["run", "__mir-llvm-run"] {
            check(run(mode, &file), mode, negative);
        }
        let dir = file.parent().unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_karac"))
            .current_dir(dir)
            .args(["build", "main.kara"])
            .output()
            .expect("karac build");
        assert!(
            out.status.success(),
            "{tag}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let exe = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
        check(Command::new(exe).output().expect("AOT exe"), tag, negative);
        let _ = std::fs::remove_dir_all(dir);
    }
}
