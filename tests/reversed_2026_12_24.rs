//! B-2026-12-24-10: reversed copies leave original collections and text intact.

use std::path::PathBuf;
use std::process::Command;

const SOURCE: &str = r#"fn main() {
    let v: Vec[char] = ['a', 'b', 'c'];
    println(f"{v.reversed()} {v}");
    let w: Vec[String] = ["x".to_string(), "y".to_string()];
    let mut reversed = w.reversed();
    println(f"{reversed} {w}");
    reversed[0].push('!');
    println(f"{reversed} {w}");
    let e: Vec[i64] = Vec.new();
    println(e.reversed());
    let single = [7];
    println(single.reversed());
    let a: Array[i64, 3] = [1, 2, 3];
    println(a.reversed());
    let view: Slice[char] = v[1..];
    println(f"{view.reversed()} {v}");
    let t: String = "abc".to_string();
    println(f"{t.reversed()} {t}");
    let u: String = "aé𝄞".to_string();
    println(f"{u.reversed()} {u}");
    let z: String = String.new();
    println(z.reversed().len());
    println("abc".reversed());
}
"#;
const WANT: &str = "[c, b, a] [a, b, c]\n[y, x] [x, y]\n[y!, x] [x, y]\n[]\n[7]\n[3, 2, 1]\n[c, b] [a, b, c]\ncba abc\n𝄞éa aé𝄞\n0\ncba\n";

fn program(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-reversed-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("main.kara");
    std::fs::write(&file, SOURCE).expect("write");
    file
}

fn check(out: std::process::Output, lane: &str) {
    assert_eq!(
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).as_ref()
        ),
        (Some(0), WANT),
        "{lane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn reversed_interpreter() {
    let file = program("interp");
    check(
        Command::new(env!("CARGO_BIN_EXE_karac"))
            .arg("__mir-run")
            .arg(&file)
            .output()
            .expect("karac"),
        "interpreter",
    );
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[cfg(feature = "llvm")]
#[test]
fn reversed_jit_and_aot() {
    let file = program("compiled");
    let dir = file.parent().unwrap();
    for lane in ["__mir-llvm-run", "run"] {
        check(
            Command::new(env!("CARGO_BIN_EXE_karac"))
                .arg(lane)
                .arg(&file)
                .output()
                .expect("karac"),
            lane,
        );
    }
    let exe = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .args(["build", "main.kara", "-o"])
        .arg(&exe)
        .output()
        .expect("build");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    check(Command::new(&exe).output().expect("AOT"), "AOT");
    let _ = std::fs::remove_dir_all(dir);
}
