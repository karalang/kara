//! B-2026-12-05-4: an array literal whose every element is a bare
//! `collect()` shares one element type, so a later use fixing it binds
//! every collect's `C`.
use std::process::Command;

fn run(src: &str, cmd: &str) -> (bool, String) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("kara-c54-{}-{cmd}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.kara");
    std::fs::write(&path, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .arg(cmd)
        .arg(&path)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn checks_and_runs(src: &str, expected: &str) {
    let (ok, text) = run(src, "check");
    assert!(ok, "check failed: {text}");
    let (ok, text) = run(src, "__mir-run");
    assert!(ok, "run failed: {text}");
    assert_eq!(text.trim(), expected);
}

#[test]
fn an_all_collect_array_fixed_by_a_later_use_runs() {
    checks_and_runs(
        "fn total(rows: ref Vec[Vec[i64]]) -> i64 { rows[0].len() + rows[1].len() }\nfn main() { let a = [1, 2, 3].to_vec(); let b = [4, 5].to_vec(); let rows = [a.iter().map(|x| x + 1).collect(), b.iter().map(|x| x + 1).collect()]; println(total(rows)); }\n",
        "5",
    );
    checks_and_runs(
        "fn main() { let a = [1, 2, 3].to_vec(); let b = [4, 5].to_vec(); let rows = [a.iter().map(|x| x + 1).collect(), b.iter().map(|x| x + 1).collect()]; let rows2: Vec[Vec[i64]] = rows; println(f\"{rows2}\"); }\n",
        "[[2, 3, 4], [5, 6]]",
    );
}

#[test]
fn an_all_collect_array_nothing_fixes_is_still_refused() {
    let (ok, text) = run(
        "fn main() { let a = [1, 2].to_vec(); let rows = [a.iter().map(|x| x + 1).collect(), a.iter().map(|x| x + 2).collect()]; println(f\"{rows}\"); }\n",
        "check",
    );
    assert!(!ok && text.contains("E0238"), "{text}");
}
