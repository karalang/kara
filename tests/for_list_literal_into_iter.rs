//! B-2026-12-03-72, kata 3091: `karac fix` on `for made in [a, b] {
//! next.push(made) }` wrote `next.push(made.clone())`, though its message
//! named `.into_iter()` first. A list literal is a temporary nothing else
//! names, so the loop can move its elements out: the move out of the
//! element, and a `let mut m = made;` over it, now take `.into_iter()` on
//! the literal, as they do over an owned local nothing uses after the loop
//! (B-2026-11-07-30, B-2026-12-02-208), and no copy is made.

mod common;

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn file(src: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "karac-for-list-literal-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, src).unwrap();
    f
}

fn karac(args: &[&str], f: &std::path::Path) -> (bool, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(f)
        .output()
        .unwrap();
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).to_string(),
        String::from_utf8_lossy(&o.stderr).to_string(),
    )
}

/// `karac fix` until nothing changes; the fixed text checks clean and
/// prints `out` on the interpreter and, with the backend, compiled.
fn mend(src: &str, out: &str) -> String {
    let f = file(src);
    let mut text = src.to_string();
    for _ in 0..6 {
        karac(&["fix"], &f);
        let now = std::fs::read_to_string(&f).unwrap();
        if now == text {
            break;
        }
        text = now;
    }
    let (clean, o, e) = karac(&["check"], &f);
    assert!(clean, "still refused after the fix:\n{text}\n{o}{e}");
    let backends: &[&str] = if cfg!(feature = "llvm") {
        &["__mir-run", "__mir-llvm-run"]
    } else {
        &["__mir-run"]
    };
    for cmd in backends {
        let (ok, o, e) = karac(&[cmd], &f);
        if *cmd != "__mir-run"
            && common::link_or_skip(if ok { Ok(()) } else { Err(e.clone()) }).is_none()
        {
            continue;
        }
        assert!(ok, "{cmd}: {e}");
        assert_eq!(o, out, "{cmd}\n{text}");
    }
    text
}

#[test]
fn a_push_out_of_a_list_literal_takes_into_iter_b_2026_12_03_72() {
    let text = mend(
        "fn main() {
    let a: String = \"x\";
    let b: String = \"y\";
    let mut next: Vec[String] = Vec.new();
    for made in [a, b] {
        next.push(made);
    }
    println(f\"{next.len()} {next[1]}\");
}
",
        "2 y\n",
    );
    assert!(text.contains("for made in [a, b].into_iter() {"), "{text}");
    assert!(!text.contains(".clone()"), "{text}");
}

#[test]
fn a_let_mut_over_a_list_literal_element_takes_into_iter() {
    let text = mend(
        "fn main() {
    let a: String = \"x\";
    let b: String = \"y\";
    let mut next: Vec[String] = Vec.new();
    for made in [a, b] {
        let mut m = made;
        m.push_str(\"!\");
        next.push(m);
    }
    println(f\"{next[0]} {next[1]}\");
}
",
        "x! y!\n",
    );
    assert!(text.contains("for made in [a, b].into_iter() {"), "{text}");
    assert!(text.contains("let mut m = made;"), "{text}");
    assert!(!text.contains(".clone()"), "{text}");
}
