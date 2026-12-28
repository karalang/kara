//! B-2026-12-26-2: a written nested impl receiver shape cannot match an owned
//! scalar or an unrelated rigid parameter. A delayed receiver must be checked
//! again after inference settles its type.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn program(tag: &str, src: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("karac-receiver-shape-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("main.kara");
    std::fs::write(&path, src).expect("write");
    path
}

fn karac(cmd: &str, path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(cmd)
        .arg(path)
        .output()
        .expect("karac")
}

const WRAPS: &str = r#"struct Wrap[T] { value: T }
impl[T] Wrap[ref T] { fn only_ref(ref self) -> i64 { 7 } }
impl[T] Wrap[Vec[T]] { fn only_vec(ref self) -> i64 { 8 } }
"#;

#[test]
fn owned_option_cloned_is_rejected_before_lowering() {
    for (i, src) in [
        "fn main() { let n: Option[i64] = Some(2); let x: Option[i64] = n.cloned(); println(x); }",
        "fn main() { let n: Option[i64] = None; let x: Option[i64] = n.cloned(); println(x); }",
        "fn f[T: Clone](n: own Option[T]) -> Option[T] { n.cloned() } fn main() { println(f(Some(2))); }",
        "fn main() { let mut n = None; let x: Option[i64] = n.cloned(); n = Some(2); println(x); println(n); }",
        "fn main() { let g: Vec[Vec[i64]] = [[1, 2]]; let x: Option[i64] = g.iter().map(|r| r.len()).max().cloned(); println(x); }",
    ]
    .iter()
    .enumerate()
    {
        let p = program(&format!("owned-{i}"), src);
        let out = karac("check", &p);
        let msg = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "accepted {src}");
        assert!(msg.contains("E0236") && msg.contains("cloned"), "{src}: {msg}");
        assert!(!msg.contains("E0516"), "{src}: {msg}");
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }
}

#[test]
fn nested_receiver_specializations_reject_unrelated_type_shapes() {
    for (i, body) in [
        "fn main() { let w = Wrap { value: 3 }; println(w.only_ref()); }",
        "fn main() { let w = Wrap { value: 3 }; println(w.only_vec()); }",
        "fn f[T](w: ref Wrap[T]) -> i64 { w.only_vec() } fn main() { let w = Wrap { value: 3 }; println(f(w)); }",
    ]
    .iter()
    .enumerate()
    {
        let src = format!("{WRAPS}{body}");
        let p = program(&format!("shape-{i}"), &src);
        let out = karac("check", &p);
        let msg = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "accepted {src}");
        assert!(msg.contains("E0236"), "{src}: {msg}");
        assert!(!msg.contains("E0516"), "{src}: {msg}");
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }
}

const VALID: &str = r#"fn main() {
    let n: Option[i64] = Some(2);
    let x: Option[i64] = n.as_ref().cloned();
    println(x);
    let e: Option[i64] = None;
    println(e.as_ref().cloned());
    let mut m: Map[i64, i64] = Map.new();
    m.insert(1, 2);
    println(m.get(1).cloned());
    println(m.get(0).cloned());
    let v: Vec[i64] = [1, 2];
    println(v.iter().max().cloned());
    let g: Vec[Vec[i64]] = [[1, 2]];
    println(g.iter().map(|r| r.len()).max());
    let w = Wrap { value: [3] };
    println(w.only_vec());
}
"#;
const WANT: &str = "Some(2)\nNone\nSome(2)\nNone\nSome(2)\nSome(2)\n8\n";

fn assert_success(out: Output, lane: &str) {
    assert!(
        out.status.success(),
        "{lane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), WANT, "{lane}");
}

#[test]
fn valid_borrowed_and_nested_receivers_interp() {
    let p = program("interp", &format!("{WRAPS}{VALID}"));
    assert_success(karac("__mir-run", &p), "interpreter");
    let _ = std::fs::remove_dir_all(p.parent().unwrap());
}

#[cfg(feature = "llvm")]
#[test]
fn valid_borrowed_and_nested_receivers_compiled() {
    let p = program("compiled", &format!("{WRAPS}{VALID}"));
    for lane in ["__mir-llvm-run", "run"] {
        assert_success(karac(lane, &p), lane);
    }
    let dir = p.parent().unwrap();
    let exe = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .current_dir(dir)
        .args(["build", "main.kara", "-o"])
        .arg(&exe)
        .output()
        .expect("karac build");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_success(Command::new(exe).output().expect("AOT exe"), "AOT");
    let _ = std::fs::remove_dir_all(dir);
}
