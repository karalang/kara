//! B-2026-12-24-2: VecDeque.from builds a deque in input order.

use std::path::PathBuf;
use std::process::Command;

const SOURCE: &str = r#"fn main() {
    let input: Vec[i64] = [1, 2, 3];
    let mut d: VecDeque[i64] = VecDeque.from(input);
    d.push_back(4);
    d.push_front(0);
    println(f"{d} {d.len()}");
    println(f"{d.pop_front()} {d.pop_back()} {d}");
    let e: VecDeque[i64] = VecDeque.from(Vec.new());
    println(f"{e} {e.is_empty()}");
    let w: VecDeque[String] = VecDeque.from(["a".to_string(), "b".to_string()].to_vec());
    println(w);
}
"#;
const WANT: &str = "[0, 1, 2, 3, 4] 5\nSome(0) Some(4) [1, 2, 3]\n[] true\n[a, b]\n";
const DIRECT: &str = "fn main() { let d: VecDeque[i64] = VecDeque.from([1, 2, 3]); println(d); }\n";

fn program(tag: &str, src: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("karac-vecdeque-from-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("main.kara");
    std::fs::write(&file, src).expect("write");
    file
}

fn check(out: std::process::Output, lane: &str, want: &str) {
    assert_eq!(
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).as_ref()
        ),
        (Some(0), want),
        "{lane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn vecdeque_from_vec_interp() {
    let file = program("interp", SOURCE);
    check(
        Command::new(env!("CARGO_BIN_EXE_karac"))
            .arg("__mir-run")
            .arg(&file)
            .output()
            .expect("karac"),
        "interpreter",
        WANT,
    );
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn vecdeque_from_direct_list() {
    let file = program("literal", DIRECT);
    check(
        Command::new(env!("CARGO_BIN_EXE_karac"))
            .arg("__mir-run")
            .arg(&file)
            .output()
            .expect("karac"),
        "direct list",
        "[1, 2, 3]\n",
    );
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[cfg(feature = "llvm")]
#[test]
fn vecdeque_from_vec_jit_and_aot() {
    let file = program("compiled", SOURCE);
    let dir = file.parent().unwrap();
    for lane in ["__mir-llvm-run", "run"] {
        check(
            Command::new(env!("CARGO_BIN_EXE_karac"))
                .arg(lane)
                .arg(&file)
                .output()
                .expect("karac"),
            lane,
            WANT,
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
    check(Command::new(&exe).output().expect("AOT"), "AOT", WANT);
    let _ = std::fs::remove_dir_all(dir);
}
