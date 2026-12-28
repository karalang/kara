//! B-2026-12-25-8: a direct empty-list fallback takes its element type
//! from a borrowed Vec payload, without extending the temporary's lifetime.

use std::path::{Path, PathBuf};
use std::process::Command;

const SRC: &str = r#"fn main() {
    let mut m: Map[i64, Vec[i64]] = Map.new();
    m.insert(1, [3, 4]);
    println((m.get(0) ?? []).len());
    println((m.get(1) ?? []).len());
    println((m.get(0) ?? Vec[]).len());
    println((m.get(1) ?? Vec[])[1]);
    let empty: Vec[i64] = [];
    let r = m.get(0) ?? empty;
    println(r.len());
    let opt: Option[ref Vec[i32]] = None;
    println((opt ?? []).len());
    let opt_mut: Option[mut ref Vec[i32]] = None;
    println((opt_mut ?? []).len());
    let owned: Option[Vec[i32]] = None;
    println((owned ?? []).len());
    let nested: Option[(i64, Vec[i32])] = None;
    let t = nested ?? (7, []);
    println(f"{t.0} {t.1.len()}");
}
"#;
const WANT: &str = "0\n2\n0\n4\n0\n0\n0\n0\n7 0\n";

fn program(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-coalesce-borrowed-{tag}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("main.kara");
    std::fs::write(&path, src).expect("write");
    path
}

fn karac(cmd: &str, path: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(cmd)
        .arg(path)
        .output()
        .expect("karac")
}

fn assert_success(out: std::process::Output, lane: &str) {
    assert!(
        out.status.success(),
        "{lane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), WANT, "{lane}");
}

#[test]
fn nil_coalesce_borrowed_empty_vector_interp() {
    let p = program("interp", SRC);
    assert_success(karac("__mir-run", &p), "interpreter");
    let _ = std::fs::remove_dir_all(p.parent().unwrap());
}

#[cfg(feature = "llvm")]
#[test]
fn nil_coalesce_borrowed_empty_vector_compiled() {
    let p = program("compiled", SRC);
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

#[test]
fn nil_coalesce_borrowed_empty_vector_still_rejects_escape_and_mismatch() {
    for (i, (src, diagnostic)) in [
        (
            "fn main() { let m: Map[i64, Vec[i64]] = Map.new(); let p = m.get(0) ?? []; println(p.len()); }",
            "a reference to a temporary outlives its statement",
        ),
        (
            "fn main() { let opt: Option[ref Vec[i64]] = None; println((opt ?? [\"bad\".to_string()]).len()); }",
            "error[E0200]",
        ),
        (
            "fn main() { let opt: Option[ref i64] = None; println((opt ?? []).len()); }",
            "error[E0200]",
        ),
    ]
    .iter()
    .enumerate()
    {
        let p = program(&format!("negative-{i}"), src);
        let out = karac("check", &p);
        let msg = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "accepted {src}");
        assert!(msg.contains(diagnostic), "{src}: {msg}");
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }
}
